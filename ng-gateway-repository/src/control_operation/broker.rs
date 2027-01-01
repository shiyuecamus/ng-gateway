//! Durable broker evidence shares the operation transaction. Linking a
//! redelivery never recreates the operation or issues a dispatch permit.

use super::{begin_write, integer, invalid, statement, ControlError, SqliteControlOperations};
use crate::writer::{SqliteWriter, WriteAdmission, WriteClass, WriteCommand, WriteCommit};
use chrono::Utc;
use ng_gateway_domain::{
    domain::control::{BrokerDelivery, ControlOperation},
    settings::BrokerLimits,
};
use ng_gateway_models::{
    broker::{BrokerPosition, IngressReceipt, Refusal, RejectionId},
    identity::{AppId, AppRevision, BusinessKey, MessageDigest, OperationId},
};
use ng_gateway_runtime::admission::ByteLease;
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction};
use sha2::{Digest, Sha256};
use std::mem::size_of;
use uuid::Uuid;

/// Business keys can contain original caller data. Only a scoped commitment
/// is needed to exclude a later execution, independently of the broker position.
struct DeniedKey([u8; 32]);
impl From<&BusinessKey> for DeniedKey {
    fn from(key: &BusinessKey) -> Self {
        Self(
            Sha256::new()
                .chain_update(b"ng-gateway/broker-denied/v1\0")
                .chain_update(key.as_ref().as_bytes())
                .finalize()
                .into(),
        )
    }
}

pub(super) struct Delivery {
    denied_key: Option<DeniedKey>,
    app: AppId,
    revision: AppRevision,
    position: String,
    digest: MessageDigest,
    length: i64,
    limits: BrokerLimits,
    _credit: ByteLease,
}

impl Delivery {
    /// Serialize the typed coordinate once, outside the exclusive writer.
    /// MQTT packet identifiers may be reused by a later RPC in the same session.
    pub(super) fn prepare(
        writer: &SqliteWriter,
        input: &BrokerDelivery,
    ) -> Result<Self, ControlError> {
        if !input.record.position.validate() || input.limits.validate().is_err() {
            return Err(invalid("invalid broker receipt scope"));
        }
        let credit = writer.retain_input(8192 + size_of::<Self>())?;
        let position = match &input.record.position {
            BrokerPosition::ThingsBoard { .. } => {
                serde_json::to_string(&(&input.record.position, input.record.digest))?
            }
            other => serde_json::to_string(other)?,
        };
        if position.len() > 8192 {
            return Err(invalid("broker position exceeds its admitted size"));
        }
        Ok(Self {
            denied_key: None,
            app: input.app,
            revision: input.revision,
            position,
            digest: input.record.digest,
            length: integer(input.record.length)?,
            limits: input.limits,
            _credit: credit,
        })
    }

    pub(super) fn backing(&self) -> usize {
        self._credit.bytes()
    }

    pub(super) fn check_caller(&self, principal: &str, scope: &str) -> Result<(), ControlError> {
        if scope != "control" || principal != format!("app:{}", self.app) {
            return Err(invalid("broker position belongs to another caller"));
        }
        Ok(())
    }

    /// Check only a new registration, under its writer lock. Replays of an
    /// existing operation still return its exact original identity.
    pub(super) async fn require_new_intent(
        &self,
        tx: &DatabaseTransaction,
        key: &BusinessKey,
    ) -> Result<(), ControlError> {
        let row=tx.query_one_raw(statement(
            "SELECT refusal FROM broker_ingress WHERE application_id=? AND denied_key=? AND expires_ms>? ORDER BY expires_ms DESC LIMIT 1",
            vec![i32::from(self.app).into(),DeniedKey::from(key).0.to_vec().into(),Utc::now().timestamp_millis().into()],
        )).await?;
        if let Some(row) = row {
            let reason = match row.try_get::<String>("", "refusal")?.as_str() {
                "permission_denied" => Refusal::PermissionDenied,
                "invalid_control" => Refusal::InvalidControl,
                _ => return Err(invalid("invalid rejected business identity")),
            };
            return Err(ControlError::PreviouslyRefused(reason));
        }
        Ok(())
    }

    fn charge(&self) -> usize {
        self.position.len() + 256 + self.denied_key.as_ref().map_or(0, |key| key.0.len())
    }

    /// Only the first successful insert can authorize a new delivery. All
    /// reads and the footprint update are protected by the same writer.
    pub(super) async fn record(
        &self,
        tx: &DatabaseTransaction,
        outcome: Outcome,
    ) -> Result<IngressReceipt, ControlError> {
        let now = Utc::now().timestamp_millis();
        let limits = self.limits;
        let app = i32::from(self.app);
        let revision = i64::from(self.revision);
        let digest = self.digest.to_string();
        let previous = tx
            .query_one_raw(statement(
                "SELECT receipt_id,operation_id,refusal,payload_digest,payload_bytes,attempts
             FROM broker_ingress WHERE application_id=? AND app_revision=? AND position=?",
                vec![app.into(), revision.into(), self.position.as_str().into()],
            ))
            .await?;
        if let Some(row) = previous {
            let operation = row.try_get::<Option<String>>("", "operation_id")?;
            if row.try_get::<String>("", "payload_digest")? != digest
                || row.try_get::<i64>("", "payload_bytes")? != self.length
                || operation != outcome.operation().map(|id| id.to_string())
            {
                return Err(ControlError::IdempotencyConflict);
            }
            let attempts = row.try_get::<i64>("", "attempts")?;
            let key = row.try_get::<String>("", "receipt_id")?;
            let id = rejection_id(&key)?;
            // The count includes the first delivery. Once the retry counter
            // saturates, return the existing immutable proof read-only. Losing
            // the last network ACK cannot make a committed fact disappear.
            if attempts <= i64::from(limits.redeliveries) {
                let changed = tx.execute_raw(statement(
                    "UPDATE broker_ingress SET attempts=attempts+1 WHERE receipt_id=? AND attempts=?",
                    vec![key.into(),attempts.into()])).await?;
                if changed.rows_affected() != 1 {
                    return Err(invalid("delivery receipt changed"));
                }
            }
            return match outcome {
                Outcome::Operation(operation) => Ok(IngressReceipt::Registered(operation)),
                Outcome::Refusal(_) => Ok(
                    if row.try_get::<String>("", "refusal")? == Refusal::Malformed.as_str() {
                        IngressReceipt::InvalidPayload(id)
                    } else {
                        IngressReceipt::Rejected(id)
                    },
                ),
            };
        }
        let refusal = match outcome {
            Outcome::Refusal(reason) => Some(reason),
            _ => None,
        };
        let (records, maximum) = if refusal.is_some() {
            (limits.refusals, limits.refusal_bytes)
        } else {
            (limits.registrations, limits.registration_bytes)
        };
        let cost = u64::try_from(self.charge()).map_err(|_| ControlError::CapacityExhausted)?;
        let expiry = now
            .checked_add(integer(limits.retention_ms)?)
            .ok_or(ControlError::CapacityExhausted)?;
        let receipt = Uuid::new_v4();
        let inserted = tx.execute_raw(statement(
            "INSERT INTO broker_ingress(receipt_id,application_id,app_revision,position,payload_digest,
                  payload_bytes,operation_id,refusal,denied_key,attempts,accepted_ms,expires_ms,retained_bytes)
             SELECT ?,?,?,?,?,?,?,?,?,1,?,?,? FROM broker_ingress_usage
             WHERE refusals=? AND records<? AND retained_bytes<=?",
            vec![receipt.to_string().into(),app.into(),revision.into(),self.position.as_str().into(),
                 digest.into(),self.length.into(),outcome.operation().map(|id|id.to_string()).into(),
                 refusal.map(Refusal::as_str).into(),self.denied_key.as_ref().map(|key|key.0.to_vec()).into(),now.into(),expiry.into(),integer(cost)?.into(),
                 refusal.is_some().into(),i64::from(records).into(),
                 integer(maximum.checked_sub(cost).ok_or(ControlError::CapacityExhausted)?)?.into()])).await?;
        if inserted.rows_affected() != 1 {
            return Err(ControlError::CapacityExhausted);
        }
        match outcome {
            Outcome::Operation(id) => Ok(IngressReceipt::Registered(id)),
            Outcome::Refusal(reason) => {
                let id = RejectionId::try_from(receipt)
                    .map_err(|_| invalid("empty rejection identity"))?;
                Ok(if reason == Refusal::Malformed {
                    IngressReceipt::InvalidPayload(id)
                } else {
                    IngressReceipt::Rejected(id)
                })
            }
        }
    }
}

fn rejection_id(value: &str) -> Result<RejectionId, ControlError> {
    Uuid::parse_str(value)
        .and_then(RejectionId::try_from)
        .map_err(|_| invalid("invalid broker receipt identity"))
}

#[derive(Clone, Copy)]
pub(super) enum Outcome {
    Operation(OperationId),
    Refusal(Refusal),
}
impl Outcome {
    fn operation(self) -> Option<OperationId> {
        match self {
            Self::Operation(id) => Some(id),
            Self::Refusal(_) => None,
        }
    }
}

/// A page owns a separate transaction. Refusing a later operation can never
/// roll back retired evidence or repeatedly scan another quota pool's prefix.
struct Retire {
    refusals: bool,
    cutoff: i64,
    limit: usize,
}

#[async_trait::async_trait]
impl WriteCommand for Retire {
    type Output = u64;
    type Error = ControlError;

    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<u64, ControlError> {
        let tx = begin_write(db).await?;
        let result = tx
            .execute_raw(statement(
                "DELETE FROM broker_ingress WHERE receipt_id IN
                (SELECT receipt_id FROM broker_ingress WHERE (refusal IS NOT NULL)=?
                 AND expires_ms<=? ORDER BY expires_ms,receipt_id LIMIT ?)",
                vec![
                    self.refusals.into(),
                    self.cutoff.into(),
                    integer(self.limit as u64)?.into(),
                ],
            ))
            .await
            .map(|outcome| outcome.rows_affected())
            .map_err(ControlError::from);
        commit.conclude(tx, result).await
    }
}

impl SqliteControlOperations {
    /// Use the indexed prefix only when expired rows exist. A new delivery
    /// needs at most 8480 bytes; every old receipt frees at least 256 bytes.
    /// Large quota reductions make durable page-sized progress on each call.
    pub(super) async fn reclaim_deliveries(
        &self,
        input: &Delivery,
        refusals: bool,
    ) -> Result<(), ControlError> {
        let cutoff = Utc::now().timestamp_millis();
        let page = self.writer.recovery_batch().clamp(1, 16);
        let (count, bytes) = if refusals {
            (input.limits.refusals, input.limits.refusal_bytes)
        } else {
            (input.limits.registrations, input.limits.registration_bytes)
        };
        let charge = input.charge();
        let pages = charge.div_ceil(256).div_ceil(page);
        for round in 0..pages {
            let Some(usage) = self.db.query_one_raw(statement(
                "SELECT records,retained_bytes FROM broker_ingress_usage WHERE refusals=?1
                 AND EXISTS (SELECT 1 FROM broker_ingress WHERE (refusal IS NOT NULL)=?1 AND expires_ms<=?2)",
                vec![refusals.into(),cutoff.into()])).await? else {break};
            if round > 0
                && usage.try_get::<i64>("", "records")? < i64::from(count)
                && usage.try_get::<i64>("", "retained_bytes")?
                    <= integer(bytes)?.saturating_sub(charge as i64)
            {
                break;
            }
            let admission = WriteAdmission {
                class: WriteClass::Maintenance,
                bytes: size_of::<Retire>(),
                work: page + 1,
                deadline: None,
            };
            let retired = self
                .writer
                .submit(admission, || {
                    Ok(Retire {
                        refusals,
                        cutoff,
                        limit: page,
                    })
                })
                .await?;
            if retired < page as u64 {
                break;
            }
        }
        Ok(())
    }

    /// Record the transport position of an already committed exact intent. This
    /// path cannot dispatch or modify the control or its original evidence.
    pub async fn link_redelivery(
        &self,
        source: &BrokerDelivery,
        operation: &ControlOperation,
    ) -> Result<(), ControlError> {
        let delivery = Delivery::prepare(&self.writer, source)?;
        delivery.check_caller(&operation.principal, &operation.scope)?;
        let id = operation.operation_id;
        let result = self
            .retain_delivery(delivery, Outcome::Operation(id))
            .await?;
        if result != IngressReceipt::Registered(id) {
            return Err(invalid("unrelated delivery receipt"));
        }
        Ok(())
    }

    /// Only a committed refusal permits the consumer to stop redelivery.
    pub async fn reject_delivery(
        &self,
        source: &BrokerDelivery,
        reason: Refusal,
        key: Option<&BusinessKey>,
    ) -> Result<IngressReceipt, ControlError> {
        let mut delivery = Delivery::prepare(&self.writer, source)?;
        if matches!(reason, Refusal::PermissionDenied | Refusal::InvalidControl) {
            delivery.denied_key = key.map(DeniedKey::from);
        }
        if reason == Refusal::PermissionDenied && delivery.denied_key.is_none() {
            return Err(invalid(
                "a permission refusal requires the original business key",
            ));
        }
        self.retain_delivery(delivery, Outcome::Refusal(reason))
            .await
    }

    async fn retain_delivery(
        &self,
        delivery: Delivery,
        outcome: Outcome,
    ) -> Result<IngressReceipt, ControlError> {
        self.reclaim_deliveries(&delivery, matches!(outcome, Outcome::Refusal(_)))
            .await?;
        let admission = WriteAdmission {
            class: WriteClass::Control,
            bytes: delivery.backing(),
            work: 4,
            deadline: None,
        };
        self.writer
            .submit(admission, || Ok(Retain { delivery, outcome }))
            .await
    }
}

struct Retain {
    delivery: Delivery,
    outcome: Outcome,
}

#[async_trait::async_trait]
impl WriteCommand for Retain {
    type Output = IngressReceipt;
    type Error = ControlError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<IngressReceipt, ControlError> {
        let tx = begin_write(db).await?;
        let result = self.delivery.record(&tx, self.outcome).await;
        commit.conclude(tx, result).await
    }
}
