//! Original stored event initializer, used only for inert native differential tests.
use super::*;
use crate::control_operation::{self, positive};
use sea_orm::QueryResult;

/// Preserve the original full event field order without a receiving implementation.
pub(super) fn event(row: QueryResult) -> Result<ControlAuthorityEvent, ControlError> {
    Ok(ControlAuthorityEvent {
        id: positive(row.try_get("", "id")?)?,
        authority_id: row.try_get::<String>("", "authority_id")?.parse()?,
        device_id: row
            .try_get::<Option<i32>>("", "device_id")?
            .map(TryInto::try_into)
            .transpose()
            .map_err(|_| control_operation::invalid("invalid route device_id"))?,
        kind: row.try_get("", "kind")?,
        principal: row.try_get("", "principal")?,
        reason: row.try_get("", "reason")?,
        snapshot: serde_json::from_str(&row.try_get::<String>("", "snapshot")?)?,
        evidence: row
            .try_get::<Option<String>>("", "evidence")?
            .map(|value| serde_json::from_str(&value))
            .transpose()?,
        recorded_at: row.try_get("", "recorded_at")?,
    })
}
