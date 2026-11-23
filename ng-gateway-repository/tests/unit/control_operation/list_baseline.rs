//! Test-only exact pre-149 page semantics; no control registration is used.
use super::super::super::{invalid, positive, statement, uuid};
use super::*;
use sea_orm::ConnectionTrait;

pub(super) async fn original(
    db: &DatabaseConnection,
    search: ControlOperationSearch<'_>,
) -> Result<ControlOperationPage, ControlError> {
    if !(1..=100).contains(&search.limit)
        || search.unresolved_only && search.state.is_some()
        || search.channel_id.is_some_and(|id| id <= 0)
        || search.device_id.is_some_and(|id| id <= 0)
        || search
            .from
            .zip(search.until)
            .is_some_and(|(from, until)| from >= until)
        || search.before.is_some_and(|sequence| sequence <= 0)
    {
        return Err(invalid("invalid control operation search bounds"));
    }
    let mut sql = String::from("SELECT d.record_sequence,o.operation_id,o.principal,o.scope,o.channel_id,o.device_id,o.authority_id,o.state,o.created_at,o.updated_at FROM control_operation_discovery d JOIN control_operation o ON o.operation_id=d.operation_id WHERE 1=1");
    let mut values = Vec::new();
    if let Some(principal) = search.principal {
        sql.push_str(" AND d.principal=?");
        values.push(principal.into());
    }
    if search.unresolved_only {
        sql.push_str(" AND d.state NOT IN ('serviceAccepted','partialServiceAccepted','partialProtocolCompleted','protocolSucceeded','protocolRejected','failedBeforeDispatch','cancelled','expired','resolvedByOperator')");
    }
    if let Some(state) = search.state {
        sql.push_str(" AND d.state=?");
        values.push(state.to_string().into());
    }
    if let Some(channel_id) = search.channel_id {
        sql.push_str(" AND d.channel_id=?");
        values.push(channel_id.into());
    }
    if let Some(device_id) = search.device_id {
        sql.push_str(" AND d.device_id=?");
        values.push(device_id.into());
    }
    if let Some(authority_id) = search.authority_id {
        sql.push_str(" AND d.authority_id=?");
        values.push(authority_id.to_string().into());
    }
    if let Some(from) = search.from {
        sql.push_str(" AND d.created_at_key>=?");
        values.push(creation_key(from).into());
    }
    if let Some(until) = search.until {
        sql.push_str(" AND d.created_at_key<?");
        values.push(creation_key(until).into());
    }
    if let Some(sequence) = search.before {
        sql.push_str(" AND d.record_sequence<?");
        values.push(sequence.into());
    }
    sql.push_str(" ORDER BY d.record_sequence DESC LIMIT ?");
    values.push((i64::from(search.limit) + 1).into());
    let mut rows = db.query_all_raw(statement(&sql, values)).await?;
    let has_more = rows.len() > search.limit as usize;
    rows.truncate(search.limit as usize);
    let next_cursor = if has_more {
        let row = rows
            .last()
            .ok_or_else(|| invalid("control page unexpectedly lacks a cursor row"))?;
        Some(ControlOperationCursor {
            sequence: positive(row.try_get("", "record_sequence")?)?.to_string(),
        })
    } else {
        None
    };
    let items = rows
        .into_iter()
        .map(original_summary)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ControlOperationPage { items, next_cursor })
}

fn original_summary(row: QueryResult) -> Result<ControlOperationSummary, ControlError> {
    Ok(ControlOperationSummary {
        record_sequence: positive(row.try_get("", "record_sequence")?)?.to_string(),
        operation_id: uuid(&row.try_get::<String>("", "operation_id")?)?,
        principal: row.try_get("", "principal")?,
        scope: row.try_get("", "scope")?,
        channel_id: row.try_get("", "channel_id")?,
        device_id: row.try_get("", "device_id")?,
        authority_id: row.try_get::<String>("", "authority_id")?.parse()?,
        state: row
            .try_get::<String>("", "state")?
            .parse()
            .map_err(|error: serde::de::value::Error| DbErr::Type(error.to_string()))?,
        created_at: row.try_get("", "created_at")?,
        updated_at: row.try_get("", "updated_at")?,
    })
}

/// Exact original list key encoder, retained solely for native byte differential tests.
pub(super) fn creation_key(timestamp: DateTime<Utc>) -> String {
    format!(
        "{}{:09}",
        timestamp.format("%Y-%m-%dT%H:%M:%S"),
        timestamp.timestamp_subsec_nanos()
    )
}
