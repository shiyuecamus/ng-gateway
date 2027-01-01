//! Only the mutable state and fixed limits participate in ordinary journal
//! transitions. The grant additionally reads normalized authority fields.

use super::{
    invalid, nonnegative, positive, statement, ControlError, SqliteControlOperations,
    StoredOperation,
};
use crate::control_authority::AuthorityScope;
use chrono::{DateTime, Utc};
use ng_gateway_domain::{domain::control::OperationStage, error::auth::AuthError};
use ng_gateway_models::identity::{
    BindingRevision, ChannelId, CredentialGeneration, DeviceId, OperationId,
};
use sea_orm::{ConnectionTrait, DatabaseTransaction, QueryResult};
use uuid::Uuid;

const STATUS: &str = "SELECT state,phase,phase_mask,event_count,completion_fingerprint,
    requires_release,requires_termination,cancellation_json IS NOT NULL AS cancelled,updated_at FROM control_operation WHERE operation_id=?";
const JOURNAL: &str = "SELECT state,phase,phase_mask,event_count,completion_fingerprint,
    requires_release,requires_termination,updated_at,max_events,max_event_bytes,remaining_bytes,
    max_json_depth,max_json_nodes,cancellation_json IS NOT NULL AS cancelled FROM control_operation WHERE operation_id=?";
const DISPATCH: &str = "SELECT state,phase,phase_mask,event_count,completion_fingerprint,
    requires_release,requires_termination,updated_at,max_events,max_event_bytes,remaining_bytes,
    max_json_depth,max_json_nodes,max_request_bytes,principal,credential_generation,
    channel_id,device_id,authority_binding_revision,authority_id,deadline,
    cancellation_json IS NOT NULL AS cancelled,
    EXISTS(SELECT 1 FROM control_operation_claim c WHERE c.operation_id=o.operation_id AND
        c.ordinal=0 AND c.authority_id=o.authority_id AND c.kind='wholeAuthority') AS whole
    FROM control_operation o WHERE operation_id=?";

pub(super) struct Journal {
    pub operation: OperationStage,
    pub max_events: u64,
    pub max_event_bytes: u64,
    pub remaining_bytes: u64,
    pub max_json_depth: usize,
    pub max_json_nodes: usize,
}

impl From<&StoredOperation> for Journal {
    fn from(stored: &StoredOperation) -> Self {
        Self {
            operation: OperationStage::from(&stored.operation),
            max_events: stored.max_events,
            max_event_bytes: stored.max_event_bytes,
            remaining_bytes: stored.remaining_bytes,
            max_json_depth: stored.max_json_depth,
            max_json_nodes: stored.max_json_nodes,
        }
    }
}

pub(super) struct Authorization {
    pub principal: String,
    pub credential: Option<CredentialGeneration>,
    pub channel: ChannelId,
    pub device: DeviceId,
    pub authority: AuthorityScope,
    pub revision: BindingRevision,
    pub deadline: DateTime<Utc>,
    pub max_request_bytes: u64,
}

async fn row<C: ConnectionTrait>(
    db: &C,
    sql: &'static str,
    id: OperationId,
) -> Result<QueryResult, ControlError> {
    db.query_one_raw(statement(sql, vec![id.to_string().into()]))
        .await?
        .ok_or(ControlError::Missing(id))
}

fn status(row: &QueryResult, operation_id: OperationId) -> Result<OperationStage, ControlError> {
    let phase = row
        .try_get::<Option<String>>("", "phase")?
        .map(|s| s.parse())
        .transpose()
        .map_err(|_| invalid("invalid durable control phase"))?;
    let phase_mask = u8::try_from(row.try_get::<i32>("", "phase_mask")?)
        .map_err(|_| invalid("invalid phase mask"))?;
    if phase.is_none() != (phase_mask == 0) {
        return Err(invalid("control phase differs from durable phase mask"));
    }
    Ok(OperationStage {
        operation_id,
        phase,
        phase_mask,
        cancellation_requested: row.try_get("", "cancelled")?,
        state: row
            .try_get::<String>("", "state")?
            .parse()
            .map_err(|_| invalid("invalid durable state"))?,
        completion_fingerprint: row
            .try_get::<Option<String>>("", "completion_fingerprint")?
            .map(|s| s.parse())
            .transpose()
            .map_err(|_| invalid("invalid completion fingerprint"))?,
        event_count: positive(row.try_get("", "event_count")?)?,
        requires_release: row.try_get("", "requires_release")?,
        requires_termination: row.try_get("", "requires_termination")?,
        updated_at: row.try_get("", "updated_at")?,
    })
}

impl Journal {
    fn load(row: &QueryResult, id: OperationId) -> Result<Self, ControlError> {
        Ok(Self {
            operation: status(row, id)?,
            max_events: positive(row.try_get("", "max_events")?)?,
            max_event_bytes: positive(row.try_get("", "max_event_bytes")?)?,
            remaining_bytes: nonnegative(row.try_get("", "remaining_bytes")?)?,
            max_json_depth: usize::try_from(positive(row.try_get("", "max_json_depth")?)?)
                .map_err(|_| invalid("invalid stored JSON depth"))?,
            max_json_nodes: usize::try_from(positive(row.try_get("", "max_json_nodes")?)?)
                .map_err(|_| invalid("invalid stored JSON work limit"))?,
        })
    }

    pub(super) async fn read(
        tx: &DatabaseTransaction,
        id: OperationId,
    ) -> Result<Self, ControlError> {
        Self::load(&row(tx, JOURNAL, id).await?, id)
    }

    pub(super) async fn dispatch(
        tx: &DatabaseTransaction,
        id: OperationId,
    ) -> Result<(Self, Authorization), ControlError> {
        let row = row(tx, DISPATCH, id).await?;
        let auth = Authorization {
            principal: row.try_get("", "principal")?,
            credential: row
                .try_get::<Option<i64>>("", "credential_generation")?
                .map(CredentialGeneration::try_from)
                .transpose()
                .map_err(|_| invalid("invalid credential generation"))?,
            channel: row
                .try_get::<i32>("", "channel_id")?
                .try_into()
                .map_err(|_| invalid("invalid registered channel"))?,
            device: row
                .try_get::<i32>("", "device_id")?
                .try_into()
                .map_err(|_| invalid("invalid registered device"))?,
            authority: AuthorityScope {
                authority_id: row.try_get::<String>("", "authority_id")?.parse()?,
                whole: row.try_get("", "whole")?,
            },
            revision: row
                .try_get::<i64>("", "authority_binding_revision")?
                .try_into()
                .map_err(|_| invalid("invalid physical binding revision"))?,
            deadline: row.try_get("", "deadline")?,
            max_request_bytes: positive(row.try_get("", "max_request_bytes")?)?,
        };
        Ok((Self::load(&row, id)?, auth))
    }

    /// Read only the applied stage. Check that this exact immutable request was
    /// copied into the operation row by the original trigger in this transaction.
    pub(super) async fn committed_cancellation(
        &self,
        tx: &DatabaseTransaction,
        request: Uuid,
    ) -> Result<OperationStage, ControlError> {
        let id = self.operation.operation_id;
        let applied=tx.query_one_raw(statement(
            "SELECT state,phase,phase_mask,event_count,completion_fingerprint,
             requires_release,requires_termination,cancellation_json IS NOT NULL AS cancelled,updated_at
             FROM control_operation o WHERE operation_id=? AND json_extract(cancellation_json,'$.requestId')=?
             AND EXISTS(SELECT 1 FROM control_operation_event e WHERE e.operation_id=o.operation_id
                AND e.sequence=o.event_count AND e.cancellation_json=o.cancellation_json)",
            vec![id.to_string().into(),request.to_string().into()])).await?
            .ok_or(ControlError::AuditReservationExhausted)?;
        self.applied(&applied)
    }

    fn applied(&self, row: &QueryResult) -> Result<OperationStage, ControlError> {
        let next = status(row, self.operation.operation_id)?;
        if self.operation.event_count.checked_add(1) != Some(next.event_count) {
            return Err(ControlError::AuditReservationExhausted);
        }
        Ok(next)
    }

    /// SQLite's AFTER trigger, not a locally predicted result, owns the new stage.
    pub(super) async fn committed(
        &self,
        tx: &DatabaseTransaction,
    ) -> Result<OperationStage, ControlError> {
        let id = self.operation.operation_id;
        self.applied(&row(tx, STATUS, id).await?)
    }
}

impl SqliteControlOperations {
    /// Read the operator match and prior immutable cancellation in one scalar query.
    /// A new cancellation still needs the current live owner and a transaction grant.
    pub async fn cancellation_owner(
        &self,
        id: OperationId,
        user_id: i32,
    ) -> Result<Option<bool>, ControlError> {
        let Some(found)=self.db.query_one_raw(statement(
            "SELECT principal=? AS owned,cancellation_json IS NOT NULL AS requested FROM control_operation WHERE operation_id=?",
            vec![format!("user:{user_id}").into(),id.to_string().into()])).await? else {return Ok(None)};
        if !found.try_get::<bool>("", "owned")? {
            return Err(AuthError::Forbidden.into());
        }
        Ok(Some(found.try_get("", "requested")?))
    }

    /// Read the durable stage for the owning live execution. The corresponding
    /// resolution is already retained by the invocation and is never re-decoded.
    pub async fn stage(&self, id: OperationId) -> Result<OperationStage, ControlError> {
        status(&row(&self.db, STATUS, id).await?, id)
    }
}
