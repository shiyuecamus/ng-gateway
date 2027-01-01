//! Original retained reads for differential fixtures; no registration/control behavior.
use crate::control_operation::{
    self, load, operation_from_row, positive, statement, uuid, validate_identity, ControlError,
};
use ng_gateway_domain::domain::control::{
    ControlCapacity, ControlOperation, ControlOperationEvent,
};
use ng_gateway_models::identity::OperationId;
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbErr, QueryResult};
use serde::de::value::Error as ValueError;

/// The caller owns the original transaction and its later commit/rollback boundary.
/// load first completes every operation field and the six StoredOperation tail checks.
/// Only Some then permits the original event query and sequential row conversion.
pub(super) async fn history(
    transaction: &DatabaseTransaction,
    id: OperationId,
) -> Result<Option<(ControlOperation, Vec<ControlOperationEvent>)>, ControlError> {
    let operation = load(transaction, id).await?.map(|stored| stored.operation);
    match operation {
        Some(operation) => {
            let events = transaction
                .query_all_raw(statement(
                    "SELECT * FROM control_operation_event WHERE operation_id=? ORDER BY sequence",
                    vec![id.to_string().into()],
                ))
                .await?
                .into_iter()
                .map(event_from_row)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Some((operation, events)))
        }
        None => Ok(None),
    }
}

/// Preserve native identity validation and the full original row decode before copying its ID.
pub(super) async fn identity(
    db: &DatabaseConnection,
    principal: &str,
    scope: &str,
    key: &str,
    limits: &ControlCapacity,
) -> Result<Option<OperationId>, ControlError> {
    validate_identity(principal, scope, key, limits)?;
    db.query_one_raw(statement(
        "SELECT * FROM control_operation WHERE principal=? AND scope=? AND idempotency_key=?",
        vec![principal.into(), scope.into(), key.into()],
    ))
    .await?
    .map(operation_from_row)
    .transpose()
    .map(|stored| stored.map(|stored| stored.operation.operation_id))
}

/// Preserve the original row decoding as an independent test oracle.
fn event_from_row(row: QueryResult) -> Result<ControlOperationEvent, ControlError> {
    Ok(ControlOperationEvent {
        operation_id: uuid(&row.try_get::<String>("", "operation_id")?)?,
        sequence: positive(row.try_get("", "sequence")?)?,
        completion_fingerprint: row
            .try_get::<Option<String>>("", "completion_fingerprint")?
            .map(|s| s.parse())
            .transpose()
            .map_err(|_| control_operation::invalid("invalid completion fingerprint"))?,
        cancellation: row
            .try_get::<Option<String>>("", "cancellation_json")?
            .map(|value| serde_json::from_str(&value))
            .transpose()?,
        previous_state: row
            .try_get::<Option<String>>("", "previous_state")?
            .map(|value| value.parse())
            .transpose()
            .map_err(|error: ValueError| DbErr::Type(error.to_string()))?,
        state: row
            .try_get::<String>("", "state")?
            .parse()
            .map_err(|error: ValueError| DbErr::Type(error.to_string()))?,
        phase: row
            .try_get::<Option<String>>("", "phase")?
            .map(|value| value.parse())
            .transpose()
            .map_err(|error: ValueError| DbErr::Type(error.to_string()))?,
        actor: row.try_get("", "actor")?,
        reason: row.try_get("", "reason")?,
        evidence: row
            .try_get::<Option<String>>("", "evidence")?
            .map(|value| serde_json::from_str(&value))
            .transpose()?,
        recorded_at: row.try_get("", "recorded_at")?,
    })
}
