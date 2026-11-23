//! Original retained reads for differential fixtures; no registration/control behavior.
use crate::control_operation::{
    event_from_row, load, operation_from_row, statement, validate_identity, ControlError,
};
use ng_gateway_models::domain::control::{
    ControlCapacity, ControlOperation, ControlOperationEvent,
};
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction};
use uuid::Uuid;

/// The caller owns the original transaction and its later commit/rollback boundary.
/// load first completes every operation field and the six StoredOperation tail checks.
/// Only Some then permits the original event query and sequential row conversion.
pub(super) async fn history(
    transaction: &DatabaseTransaction,
    id: Uuid,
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
) -> Result<Option<Uuid>, ControlError> {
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
