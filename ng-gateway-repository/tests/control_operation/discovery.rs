use super::*;
use ng_gateway_domain::{
    error::NGError,
    ports::control_history::{ControlHistoryPosition, ControlOperationSearch},
    web::input::{RequestInput, RequestOrigin},
};
use ng_gateway_runtime::admission::output::Output;
use ng_gateway_test_support::sqlite;
use std::{
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    time::Instant,
};

/// Admit a history read into the fixture's original independent receiving domain.
#[derive(Debug)]
struct HistoryReadOrigin {
    original: ByteBudget,
    arrived: Instant,
}

impl RequestOrigin for HistoryReadOrigin {
    fn allocation_budget(&self) -> &ByteBudget {
        &self.original
    }

    fn received_at(&self) -> Instant {
        self.arrived
    }

    fn deadline(&self) -> Option<Instant> {
        None
    }

    fn check(&self) -> StdResult<()> {
        Ok(())
    }

    fn output_owner(&self) -> StdResult<Output> {
        Err(StdErrorKind::Unsupported.into())
    }
}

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
        continuation: None,
        limit,
    }
}

#[tokio::test]
async fn retained_operations_have_bounded_owner_scoped_history_and_unresolved_discovery(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let first = operation(
        store
            .register(
                sqlite::control_registration(&request("history-one", "object:one"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let second = operation(
        store
            .register(
                sqlite::control_registration(&request("history-two", "object:two"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let mut other_request = request("other-owner", "object:other");
    other_request.principal = "app:43".into();
    let other = operation(
        store
            .register(
                sqlite::control_registration(&other_request, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    store
        .record_transition(
            first.operation_id,
            State::Registered,
            None,
            evidence(State::Expired),
            &receiving,
        )
        .await?;
    store
        .record_transition(
            second.operation_id,
            State::Registered,
            None,
            evidence(State::Indeterminate),
            &receiving,
        )
        .await?;

    let original = receiving.budget();
    let origin = Shared::try_new(original, || HistoryReadOrigin {
        original: original.clone(),
        arrived: Instant::now(),
    })?
    .map(|origin| origin as &dyn RequestOrigin);
    let input = RequestInput::new(origin, || Ok(((), ByteLease::new(original.clone()))))?;
    let retention = input.into_parts().retention;
    let path = fixture.directory().path().join("control.db");
    db.close().await?;
    fixture.close().await?;
    let (installed, db) = InstalledSqlite::open_at_with_pool(&path).await?;
    let history = installed.control_history_reader();
    let owner = history.list(search(Some("app:42"), 1), &retention).await?;
    assert_eq!(owner.items.len(), 1);
    let cursor = owner.continuation.ok_or("first page lacks a cursor")?;
    assert_eq!(
        u64::try_from(cursor.before())?,
        owner.items[0].record_sequence
    );
    assert!(
        cursor.upper() > cursor.before(),
        "The ceiling must include the later operation from the other actor"
    );
    assert_eq!(owner.items[0].operation_id, second.operation_id);
    execute(&db, "VACUUM").await?;
    drop(history);
    db.close().await?;
    installed.close().await?;
    let (installed, db) = InstalledSqlite::open_at_with_pool(&path).await?;
    let store = installed.control_operations();
    let history = installed.control_history_reader();
    let next = history
        .list(
            ControlOperationSearch {
                continuation: Some(cursor),
                ..search(Some("app:42"), 1)
            },
            &retention,
        )
        .await?;
    assert_eq!(next.items.len(), 1);
    assert_eq!(next.items[0].operation_id, first.operation_id);
    assert!(owner.items[0].record_sequence > next.items[0].record_sequence);
    assert!(next.continuation.is_none());

    let unresolved = history
        .list(
            ControlOperationSearch {
                unresolved_only: true,
                ..search(Some("app:42"), 25)
            },
            &retention,
        )
        .await?;
    assert_eq!(unresolved.items.len(), 1);
    assert_eq!(unresolved.items[0].operation_id, second.operation_id);
    assert_eq!(unresolved.items[0].state, State::Indeterminate);
    let all_unresolved = history
        .list(
            ControlOperationSearch {
                unresolved_only: true,
                ..search(None, 25)
            },
            &retention,
        )
        .await?;
    assert_eq!(all_unresolved.items.len(), 2);
    assert!(all_unresolved
        .items
        .iter()
        .any(|item| item.operation_id == other.operation_id));
    let expired = history
        .list(
            ControlOperationSearch {
                state: Some(State::Expired),
                ..search(None, 25)
            },
            &retention,
        )
        .await?;
    assert_eq!(expired.items.len(), 1);
    assert_eq!(expired.items[0].operation_id, first.operation_id);

    let by_target = history
        .list(
            ControlOperationSearch {
                channel_id: Some(1),
                device_id: Some(7),
                authority_id: Some(authority_id()),
                from: Some(first.created_at),
                until: Some(other.created_at + Duration::seconds(1)),
                ..search(None, 25)
            },
            &retention,
        )
        .await?;
    assert_eq!(by_target.items.len(), 3);
    assert!(matches!(
        history.list(
            ControlOperationSearch {
                limit: 101,
                ..search(None, 25)
            },
            &retention
        )
        .await,
        Err(NGError::ConfigurationError(message))
            if message == "invalid control input: invalid control operation search bounds"
    ));
    assert!(matches!(
        history.list(
            ControlOperationSearch {
                unresolved_only: true,
                state: Some(State::Expired),
                ..search(None, 25)
            },
            &retention
        )
        .await,
        Err(NGError::ConfigurationError(message))
            if message == "invalid control input: invalid control operation search bounds"
    ));

    let appended = operation(
        store
            .register(
                sqlite::control_registration(
                    &request("history-later", "object:after-first-page"),
                    &receiving,
                )?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let latest = history.list(search(Some("app:42"), 1), &retention).await?;
    assert_eq!(latest.items[0].operation_id, appended.operation_id);
    assert!(latest.items[0].record_sequence > u64::try_from(cursor.upper())?);
    let continuing = history
        .list(
            ControlOperationSearch {
                continuation: Some(cursor),
                ..search(Some("app:42"), 1)
            },
            &retention,
        )
        .await?;
    assert_eq!(continuing.items.len(), 1);
    assert_eq!(continuing.items[0].operation_id, first.operation_id);
    assert!(continuing.continuation.is_none());

    let pending = ControlOperationSearch {
        unresolved_only: true,
        ..search(Some("app:42"), 1)
    };
    let pending_first = history.list(pending, &retention).await?;
    assert_eq!(pending_first.items[0].operation_id, appended.operation_id);
    let pending_position = pending_first
        .continuation
        .ok_or("unresolved results require a continuation")?;
    let pending_next = history
        .list(
            ControlOperationSearch {
                continuation: Some(pending_position),
                ..pending
            },
            &retention,
        )
        .await?;
    assert_eq!(pending_next.items.len(), 1);
    assert_eq!(pending_next.items[0].operation_id, second.operation_id);
    assert!(pending_next.continuation.is_none());

    // Verify the surviving creation key with a third installation owner after retirement.
    drop(history);
    db.close().await?;
    installed.close().await?;
    let (installed, db) = InstalledSqlite::open_at_with_pool(&path).await?;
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
    assert!(plan.iter().any(|row| {
        row.try_get::<String>("", "detail")
            .is_ok_and(|detail| detail.contains("control_discovery_owner_unresolved"))
    }));
    assert!(execute(
        &db,
        "DELETE FROM control_operation_discovery WHERE record_sequence=1"
    )
    .await
    .is_err());
    db.close().await?;
    installed.close().await?;
    Ok(())
}

#[test]
fn sequence_cursor_rejects_zero_negative_and_above_snapshot() {
    for (upper, before) in [(1, 0), (1, -1), (1, 2), (0, 0)] {
        assert!(ControlHistoryPosition::new(upper, before).is_none());
    }
    let edge = ControlHistoryPosition::new(i64::MAX, i64::MAX);
    assert_eq!(edge.map(ControlHistoryPosition::upper), Some(i64::MAX));
}
