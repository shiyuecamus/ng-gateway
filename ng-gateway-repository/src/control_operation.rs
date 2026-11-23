//! Atomic durable admission and append-only control phase/evidence transitions.
//!
//! Capacity is the retained serialized audit payload plus reserved future event payloads,
//! not SQLite file size or process RSS. No network work is performed in these transactions.

mod history;
mod list;
pub(crate) mod native;
mod receiving;
mod registration;

use native::AuditArguments;

use super::control_authority::{ControlAuthorityRepository, JsonLimits};
use crate::auth_identity::AuthIdentityRepository;
use chrono::{DateTime, Utc};
use ng_gateway_models::json_copy::{self, CopyError, Source};
use ng_gateway_models::{
    authentication::{AuthenticatedPrincipal, DispatchAuthorization},
    domain::{
        control::{
            ControlCancellation, ControlCapacity, ControlOperation, ControlOperationEvent,
            ControlReconciliation, ControlTransition,
        },
        control_request::CancelControlRequest,
    },
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use ng_gateway_sdk::{
    control::{ControlOutcome, ControlSendPhase},
    control_binding::{ControlBinding, ControlBindingError, ControlFootprint, PhysicalAuthorityId},
    control_operation::ControlOperationState,
};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr, QueryResult,
    Statement, TransactionTrait, Value,
};
use serde::Serialize;
use serde_json::Value as JsonValue;
use sha2::{Digest, Sha256};
use std::io::{self, Write};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum ControlError {
    /// Original-domain receiving storage could not admit control data.
    #[error("control data admission refused")]
    ReceivingCapacity,
    #[error(transparent)]
    Authorization(#[from] ng_gateway_error::auth::AuthError),
    #[error("operator cancellation is unsupported or too late for operation {0}")]
    CancellationUnavailable(Uuid),
    #[error(transparent)]
    Database(#[from] DbErr),
    #[error(transparent)]
    Encoding(#[from] serde_json::Error),
    #[error(transparent)]
    Binding(#[from] ControlBindingError),
    #[error("invalid control input: {0}")]
    InvalidInput(String),
    #[error("control operation {0} does not exist")]
    Missing(Uuid),
    #[error("idempotency principal/scope/key has a different authenticated client request")]
    IdempotencyConflict,
    #[error("control operation {0} already has different driver completion evidence")]
    CompletionEvidenceConflict(Uuid),
    #[error("operation UUID {0} is already assigned to a different identity")]
    OperationIdConflict(Uuid),
    #[error("physical authority {authority_id} footprint {footprint:?} is occupied by unresolved operation {operation_id}")]
    TargetBusy {
        authority_id: PhysicalAuthorityId,
        footprint: ControlFootprint,
        operation_id: Uuid,
    },
    #[error("physical authority {0} does not exist")]
    AuthorityMissing(PhysicalAuthorityId),
    #[error("physical authority {0} has not been explicitly verified")]
    AuthorityUnverified(PhysicalAuthorityId),
    #[error("physical authority {0} has routes through different drivers and requires whole-authority exclusion")]
    MixedProtocolScopeRequired(PhysicalAuthorityId),
    #[error("physical authority {authority_id} is frozen by unresolved operation {operation_id}")]
    AuthorityFrozen {
        authority_id: PhysicalAuthorityId,
        operation_id: Uuid,
    },
    #[error("device {0} has no engineering control route binding")]
    RouteBindingMissing(i32),
    #[error("device {0} control route is unverified or its verified configuration changed")]
    RouteBindingUnverified(i32),
    #[error("engineering control revision changed: expected {expected}, actual {actual}")]
    EngineeringConflict { expected: u64, actual: u64 },
    #[error("durable control capacity is exhausted")]
    CapacityExhausted,
    #[error("operation {operation_id} changed: expected {expected_state:?}/{expected_phase:?}, actual {actual_state:?}/{actual_phase:?}")]
    StateConflict {
        operation_id: Uuid,
        expected_state: ControlOperationState,
        expected_phase: Option<ControlSendPhase>,
        actual_state: ControlOperationState,
        actual_phase: Option<ControlSendPhase>,
    },
    #[error(
        "operation {operation_id} cannot transition from {state:?}/{phase:?} to {requested:?}"
    )]
    InvalidTransition {
        operation_id: Uuid,
        state: ControlOperationState,
        phase: Option<ControlSendPhase>,
        requested: ControlOperationState,
    },
    #[error("control audit reservation is exhausted or inconsistent")]
    AuditReservationExhausted,
}

impl From<CopyError> for ControlError {
    fn from(error: CopyError) -> Self {
        match error {
            CopyError::Capacity => Self::ReceivingCapacity,
            CopyError::Json(error) => Self::Encoding(error),
        }
    }
}

#[derive(Debug)]
pub enum RegistrationOutcome {
    /// New durable operation with independent result ownership.
    Created(BackingOwner<ControlOperation, ByteLease>),
    /// Complete existing row, decoded before identity conflict comparison.
    Existing(BackingOwner<ControlOperation, ByteLease>),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RecoverySummary {
    pub cancelled: u64,
    pub expired: u64,
    pub indeterminate: u64,
}

struct StoredOperation {
    operation: ControlOperation,
    max_events: u64,
    max_event_bytes: u64,
    remaining_bytes: u64,
    max_json_depth: usize,
    max_json_nodes: usize,
    max_request_bytes: u64,
}

pub struct ControlOperationRepository;

/// Search retained audit records without loading their potentially large request bodies.
pub struct ControlOperationSearch<'a> {
    pub principal: Option<&'a str>,
    pub unresolved_only: bool,
    pub state: Option<ControlOperationState>,
    pub channel_id: Option<i32>,
    pub device_id: Option<i32>,
    pub authority_id: Option<PhysicalAuthorityId>,
    pub from: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub before: Option<i64>,
    pub limit: u32,
}

impl ControlOperationRepository {
    pub async fn get<C: ConnectionTrait>(
        db: &C,
        operation_id: Uuid,
    ) -> Result<Option<ControlOperation>, ControlError> {
        Ok(load(db, operation_id).await?.map(|row| row.operation))
    }

    pub async fn get_events<C: ConnectionTrait>(
        db: &C,
        operation_id: Uuid,
    ) -> Result<Vec<ControlOperationEvent>, ControlError> {
        db.query_all_raw(statement(
            "SELECT * FROM control_operation_event WHERE operation_id=? ORDER BY sequence",
            vec![operation_id.to_string().into()],
        ))
        .await?
        .into_iter()
        .map(event_from_row)
        .collect()
    }

    /// Read authenticated idempotency before resolving a possibly changed/deleted target.
    /// Registration repeats this check inside its writer transaction to close the race.
    pub async fn get_by_idempotency(
        db: &DatabaseConnection,
        principal: &str,
        scope: &str,
        key: &str,
        client_request: &JsonValue,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<BackingOwner<ControlOperation, ByteLease>>, ControlError> {
        let IdentityFingerprint {
            client_request: canonical,
            fingerprint,
        } = IdentityFingerprint::receive(principal, scope, key, client_request, limits, receiving)?;
        // The original comparison only needs the digest while the pooled lookup runs.
        drop(canonical);
        match Self::find_by_identity(db, principal, scope, key, limits, receiving).await? {
            Some(operation) if operation.fingerprint != *fingerprint => {
                Err(ControlError::IdempotencyConflict)
            }
            Some(operation) => Ok(Some(operation)),
            None => Ok(None),
        }
    }

    /// Grant exactly one possible send, committed before the caller performs I/O.
    pub async fn record_dispatch(
        db: &DatabaseConnection,
        operation_id: Uuid,
        expected_state: ControlOperationState,
        expected_phase: Option<ControlSendPhase>,
        phase: ControlSendPhase,
        authorization: Option<DispatchAuthorization>,
        receiving: &Shared<DataLease>,
    ) -> Result<ControlOperation, ControlError> {
        let transaction = begin_write(db).await?;
        let stored = required(&transaction, operation_id).await?;
        compare_stage(&stored.operation, expected_state, expected_phase)?;
        if let Some(witness) = authorization {
            if stored.operation.principal != format!("user:{}", witness.user_id) {
                return Err(invalid("dispatch user differs from registered principal"));
            }
            if stored.operation.target_snapshot["userAuthorization"]["credentialGeneration"]
                .as_str()
                != Some(witness.credential_generation.to_string().as_str())
            {
                return Err(invalid(
                    "dispatch credential differs from registered authorization",
                ));
            }
            let valid = transaction.query_one_raw(statement(
                "SELECT 1 AS allowed FROM auth_policy_state p,auth_user_state a JOIN user u ON u.id=a.user_id WHERE p.id=1 AND p.revision=? AND a.user_id=? AND a.generation=? AND a.bootstrap_required=0 AND u.status=0",
                vec![witness.policy_revision.into(), witness.user_id.into(), witness.credential_generation.into()])).await?.is_some();
            if !valid {
                return Err(invalid(
                    "user authorization changed before the dispatch grant",
                ));
            }
        } else if !stored.operation.principal.starts_with("app:") {
            return Err(invalid(
                "user control requires a current authorization witness",
            ));
        }
        ControlAuthorityRepository::validate_for_operation(
            &transaction,
            stored.operation.channel_id,
            stored.operation.device_id,
            &stored.operation.binding,
            stored.operation.authority_binding_revision,
            &JsonLimits {
                max_bytes: stored.max_request_bytes,
                max_depth: stored.max_json_depth,
                max_nodes: stored.max_json_nodes,
            },
            receiving,
        )
        .await?;
        let operation = &stored.operation;
        if operation.cancellation.is_some() && phase != ControlSendPhase::Cancel {
            return Err(ControlError::CancellationUnavailable(operation_id));
        }
        if operation.deadline <= Utc::now() {
            return Err(invalid("control deadline expired before dispatch grant"));
        }
        if !operation.state.permits_dispatch(
            operation.phase,
            operation.phase_mask,
            phase,
            operation.binding.requires_release,
        ) {
            return Err(transition_error(
                operation,
                ControlOperationState::Dispatching,
            ));
        }
        append(
            &transaction,
            &stored,
            ControlTransition {
                state: ControlOperationState::Dispatching,
                reason: format!("Durable send authorization for {phase:?}"),
                evidence: authorization.map(|witness| serde_json::json!({"userId":witness.user_id,"credentialGeneration":witness.credential_generation.to_string(),"policyRevision":witness.policy_revision.to_string()})),
            },
            None,
            Some(phase),
            Utc::now(), receiving)
        .await?;
        let operation = required(&transaction, operation_id).await?.operation;
        transaction.commit().await?;
        Ok(operation)
    }

    /// Serialize cancellation with grants in the same writer, without resolving another route.
    pub async fn request_cancellation(
        db: &DatabaseConnection,
        operation_id: Uuid,
        request: &CancelControlRequest,
        principal: &AuthenticatedPrincipal,
        policy_revision: i64,
        receiving: &Shared<DataLease>,
    ) -> Result<ControlOperation, ControlError> {
        request
            .validate()
            .map_err(|error| invalid(&error.to_string()))?;
        let transaction = begin_write(db).await?;
        AuthIdentityRepository::guard_authorized_session(&transaction, principal, policy_revision)
            .await?;
        let stored = required(&transaction, operation_id).await?;
        let operation = &stored.operation;
        let actor = format!("user:{}", principal.user_id);
        if operation.principal != actor {
            return Err(ng_gateway_error::auth::AuthError::Forbidden.into());
        }
        if operation.fingerprint != request.expected_fingerprint {
            return Err(ControlError::IdempotencyConflict);
        }
        if let Some(existing) = &operation.cancellation {
            if existing.idempotency_key != request.idempotency_key
                || existing.reason != request.reason
            {
                return Err(ControlError::IdempotencyConflict);
            }
            transaction.commit().await?;
            return Ok(stored.operation);
        }
        if transaction.query_one_raw(statement(
            "SELECT 1 AS occupied FROM control_operation WHERE json_extract(cancellation_json,'$.principal')=? AND json_extract(cancellation_json,'$.idempotencyKey')=? LIMIT 1",
            vec![actor.clone().into(),request.idempotency_key.clone().into()],
        )).await?.is_some() {
            return Err(ControlError::IdempotencyConflict);
        }
        let now = Utc::now();
        if operation.deadline <= now
            || !operation
                .state
                .permits_operator_cancel(operation.phase, operation.phase_mask)
            || operation.scope != "control"
            || !operation.binding.supports_operator_cancellation()
        {
            return Err(ControlError::CancellationUnavailable(operation_id));
        }
        ControlAuthorityRepository::validate_for_operation(
            &transaction,
            operation.channel_id,
            operation.device_id,
            &operation.binding,
            operation.authority_binding_revision,
            &JsonLimits {
                max_bytes: stored.max_request_bytes,
                max_depth: stored.max_json_depth,
                max_nodes: stored.max_json_nodes,
            },
            receiving,
        )
        .await?;
        let cancellation = ControlCancellation {
            request_id: Uuid::new_v4(),
            principal: actor.clone(),
            idempotency_key: request.idempotency_key.clone(),
            reason: request.reason.clone(),
            requested_at: now,
        };
        let cancellation_json = canonical_json(
            &serde_json::to_value(&cancellation)?,
            stored.max_event_bytes,
            stored.max_json_depth,
            stored.max_json_nodes,
        )?;
        let state = if operation.state == ControlOperationState::Registered {
            ControlOperationState::Cancelled
        } else {
            operation.state
        };
        let event = ControlOperationEvent { operation_id, sequence: operation.event_count.checked_add(1).ok_or(ControlError::AuditReservationExhausted)?, completion_fingerprint: None,
            cancellation: Some(cancellation), previous_state: Some(operation.state), state, phase: operation.phase, actor: Some(actor),
            reason: "Operator cancellation accepted before Operate; selected controls retain occupancy until correlated Cancel confirmation".into(), evidence: None, recorded_at: now };
        // The compact row projection duplicates the immutable event's cancellation bytes.
        let encoded_bytes = encoded_size(&event, stored.max_event_bytes)?
            .checked_add(cancellation_json.len() as u64)
            .ok_or(ControlError::AuditReservationExhausted)?;
        if event.sequence > stored.max_events
            || encoded_bytes > stored.max_event_bytes
            || encoded_bytes
                > stored
                    .remaining_bytes
                    .saturating_sub(stored.max_event_bytes)
        {
            return Err(ControlError::AuditReservationExhausted);
        }
        transaction.execute_raw(statement("INSERT INTO control_operation_event(operation_id,sequence,previous_state,state,phase,phase_mask,actor,reason,evidence,cancellation_json,recorded_at,encoded_bytes) VALUES(?,?,?,?,?,?,?,?,NULL,?,?,?)",
            vec![operation_id.to_string().into(),integer(event.sequence)?.into(),operation.state.to_string().into(),state.to_string().into(),operation.phase.map(|value|value.to_string()).into(),i32::from(operation.phase_mask).into(),event.actor.into(),event.reason.into(),cancellation_json.into(),now.to_rfc3339().into(),integer(encoded_bytes)?.into()])).await?;
        let result = required(&transaction, operation_id).await?.operation;
        transaction.commit().await?;
        Ok(result)
    }

    /// Persist protocol evidence; this cannot grant a send or erase an unknown result.
    pub async fn record_transition(
        db: &DatabaseConnection,
        operation_id: Uuid,
        expected_state: ControlOperationState,
        expected_phase: Option<ControlSendPhase>,
        transition: ControlTransition,
        receiving: &Shared<DataLease>,
    ) -> Result<ControlOperation, ControlError> {
        let transaction = begin_write(db).await?;
        let stored = required(&transaction, operation_id).await?;
        compare_stage(&stored.operation, expected_state, expected_phase)?;
        let requires_evidence = matches!(
            transition.state,
            ControlOperationState::PartialServiceAccepted
                | ControlOperationState::PartialProtocolCompleted
                | ControlOperationState::Selected
                | ControlOperationState::ReleasePending
                | ControlOperationState::AwaitingTermination
                | ControlOperationState::ProtocolSucceeded
                | ControlOperationState::ProtocolRejected
        ) || (transition.state == ControlOperationState::Cancelled
            && stored.operation.phase == Some(ControlSendPhase::Cancel))
            || (stored.operation.state == ControlOperationState::Registered
                && transition.state == ControlOperationState::Indeterminate);
        if requires_evidence && transition.evidence.as_ref().is_none_or(JsonValue::is_null) {
            return Err(invalid(
                "protocol state requires retained non-null evidence",
            ));
        }
        if stored.operation.state == ControlOperationState::Indeterminate
            || !stored.operation.state.permits_transition(
                stored.operation.phase,
                stored.operation.phase_mask,
                transition.state,
                stored.operation.binding.requires_termination,
                stored.operation.binding.requires_release,
            )
        {
            return Err(transition_error(&stored.operation, transition.state));
        }
        append(
            &transaction,
            &stored,
            transition,
            None,
            stored.operation.phase,
            Utc::now(),
            receiving,
        )
        .await?;
        let operation = required(&transaction, operation_id).await?.operation;
        transaction.commit().await?;
        Ok(operation)
    }

    /// Retain the owned driver's final report once, without resolving uncertainty or occupancy.
    /// Canonical replay is idempotent even after an operator has already reconciled the operation.
    pub async fn validate_completion_evidence(
        db: &DatabaseConnection,
        operation_id: Uuid,
        evidence: JsonValue,
        receiving: &Shared<DataLease>,
    ) -> Result<(), ControlError> {
        let stored = required(db, operation_id).await?;
        let canonical = JsonLimits {
            max_bytes: stored.max_event_bytes,
            max_depth: stored.max_json_depth,
            max_nodes: stored.max_json_nodes,
        }
        .canonical(&evidence, receiving)?;
        let hex_bytes = <Sha256 as Digest>::output_size()
            .checked_mul(2)
            .ok_or(ControlError::ReceivingCapacity)?;
        let mut marker_credit = receiving
            .budget()
            .reserve(hex_bytes)
            .ok_or(ControlError::ReceivingCapacity)?;
        let marker = "f".repeat(hex_bytes);
        if !marker_credit.shrink_to(marker.capacity()) {
            drop(marker);
            return Err(ControlError::ReceivingCapacity);
        }
        BackingOwner::new(marker, marker_credit)
            .consume(|marker| async {
                json_copy::parse(receiving, &canonical)?
                    .consume(|parsed| async {
                        // Use larger metadata than any real completion event, including the final
                        // fingerprint and timestamp. Validation neither reserves a send nor writes SQL.
                        let event = ControlOperationEvent {
            operation_id,
            sequence: u64::MAX,
            completion_fingerprint: Some(marker),
            cancellation: None,
            previous_state: Some(ControlOperationState::PartialProtocolCompleted),
            state: ControlOperationState::PartialProtocolCompleted,
            phase: Some(ControlSendPhase::SelectWithValue),
            actor: None,
            reason:
                "Owned driver invocation completed; evidence does not alter the durable outcome"
                    .into(),
            evidence: Some(parsed),
            recorded_at: DateTime::<Utc>::MAX_UTC,
        };
                        encoded_size(&event, stored.max_event_bytes)?;
                        Ok(())
                    })
                    .await
            })
            .await
    }

    /// Persist the single state-preserving completion report in its reserved audit slot.
    pub async fn record_completion_evidence(
        db: &DatabaseConnection,
        operation_id: Uuid,
        evidence: JsonValue,
        receiving: &Shared<DataLease>,
    ) -> Result<ControlOperation, ControlError> {
        if evidence.is_null() {
            return Err(invalid("driver completion evidence cannot be null"));
        }
        let transaction = begin_write(db).await?;
        let stored = required(&transaction, operation_id).await?;
        let canonical = JsonLimits {
            max_bytes: stored.max_event_bytes,
            max_depth: stored.max_json_depth,
            max_nodes: stored.max_json_nodes,
        }
        .canonical(&evidence, receiving)?;
        let digest = Sha256::digest(canonical.as_bytes());
        let hex_bytes = digest
            .len()
            .checked_mul(2)
            .ok_or(ControlError::ReceivingCapacity)?;
        let mut hex_credit = receiving
            .budget()
            .reserve(hex_bytes)
            .ok_or(ControlError::ReceivingCapacity)?;
        let fingerprint = hex::encode(digest);
        if !hex_credit.shrink_to(fingerprint.capacity()) {
            drop(fingerprint);
            return Err(ControlError::ReceivingCapacity);
        }
        let fingerprint = BackingOwner::new(fingerprint, hex_credit);
        if let Some(previous) = &stored.operation.completion_fingerprint {
            let recorded = transaction.query_one_raw(statement(
                "SELECT evidence FROM control_operation_event WHERE operation_id=? AND completion_fingerprint IS NOT NULL",
                vec![operation_id.to_string().into()],
            )).await?.ok_or(ControlError::AuditReservationExhausted)?;
            if previous.as_str() != fingerprint.as_str() || {
                // Compare the original typed text in place; no extra receiving String is born.
                let text = crate::native_text::text(&recorded, "evidence")
                    .map_err(|error| match error {
                        crate::native_text::TextError::Storage(
                            ng_gateway_error::storage::StorageError::DBError(error),
                        ) => ControlError::Database(error),
                        crate::native_text::TextError::Storage(_)
                        | crate::native_text::TextError::Capacity => {
                            ControlError::ReceivingCapacity
                        }
                    })?
                    .ok_or_else(|| {
                        DbErr::from(sea_orm::TryGetError::Null("\"evidence\"".into()))
                    })?;
                text != canonical.as_str()
            } {
                return Err(ControlError::CompletionEvidenceConflict(operation_id));
            }
            transaction.commit().await?;
            return Ok(stored.operation);
        }
        let event_fingerprint = receiving
            .budget()
            .format(format_args!("{fingerprint}"))
            .map_err(|_| ControlError::ReceivingCapacity)?;
        event_fingerprint.consume(|event_fingerprint| async {
        json_copy::parse(receiving, &canonical)?.consume(|parsed| async {
        let event = ControlOperationEvent {
            operation_id,
            sequence: stored
                .operation
                .event_count
                .checked_add(1)
                .ok_or(ControlError::AuditReservationExhausted)?,
            cancellation: None,
            completion_fingerprint: Some(event_fingerprint),
            previous_state: Some(stored.operation.state),
            state: stored.operation.state,
            phase: stored.operation.phase,
            actor: None,
            reason:
                "Owned driver invocation completed; evidence does not alter the durable outcome"
                    .into(),
            evidence: Some(parsed),
            recorded_at: Utc::now(),
        };
        let encoded_bytes = encoded_size(&event, stored.max_event_bytes)?;
        if event.sequence > stored.max_events || stored.remaining_bytes < stored.max_event_bytes {
            return Err(ControlError::AuditReservationExhausted);
        }
        let mut args = AuditArguments::new(receiving)?;
        args.display(format_args!("{operation_id}"))?;
        args.long(integer(event.sequence)?)?;
        args.retained(fingerprint)?;
        args.display(format_args!("{}", event.state))?;
        args.display(format_args!("{}", event.state))?;
        match event.phase {
            Some(phase) => args.display(format_args!("{phase}"))?,
            None => args.nullable_text(None)?,
        }
        args.int(i32::from(stored.operation.phase_mask))?;
        args.nullable_text(None)?;
        args.text(&event.reason)?;
        args.retained(canonical)?;
        args.timestamp(event.recorded_at)?;
        args.long(integer(encoded_bytes)?)?;
        args.execute(&transaction, "INSERT INTO control_operation_event(operation_id,sequence,completion_fingerprint,previous_state,state,phase,phase_mask,actor,reason,evidence,recorded_at,encoded_bytes) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)").await?;
        let operation = required(&transaction, operation_id).await?.operation;
        transaction.commit().await?;
        Ok(operation)
        }).await
        }).await
    }

    /// No restarted process may silently resume a previously granted send or selection.
    pub async fn recover_after_restart(
        db: &DatabaseConnection,
        now: DateTime<Utc>,
        receiving: &Shared<DataLease>,
    ) -> Result<RecoverySummary, ControlError> {
        let transaction = begin_write(db).await?;
        let rows = transaction.query_all_raw(statement("SELECT * FROM control_operation WHERE state IN ('registered','dispatching','selected','releasePending','awaitingTermination') ORDER BY operation_id", vec![])).await?;
        let mut summary = RecoverySummary::default();
        for row in rows {
            let stored = operation_from_row(row)?;
            let state = match stored.operation.state {
                ControlOperationState::Registered if stored.operation.deadline <= now => {
                    summary.expired += 1;
                    ControlOperationState::Expired
                }
                ControlOperationState::Registered => {
                    summary.cancelled += 1;
                    ControlOperationState::Cancelled
                }
                _ => {
                    summary.indeterminate += 1;
                    ControlOperationState::Indeterminate
                }
            };
            append(
                &transaction,
                &stored,
                ControlTransition {
                    state,
                    reason: "Process restarted; no automatic control retransmission".into(),
                    evidence: None,
                },
                None,
                stored.operation.phase,
                now,
                receiving,
            )
            .await?;
        }
        transaction.commit().await?;
        Ok(summary)
    }

    /// Verify late protocol evidence or record an operator's independent resolution.
    pub async fn reconcile_unresolved(
        db: &DatabaseConnection,
        operation_id: Uuid,
        resolution: ControlReconciliation,
        receiving: &Shared<DataLease>,
    ) -> Result<ControlOperation, ControlError> {
        let transaction = begin_write(db).await?;
        let stored = required(&transaction, operation_id).await?;
        // A unique late-selection note consumes a reserved evidence slot, not a graph edge.
        let selection_note = matches!(
            &resolution,
            ControlReconciliation::VerifiedSelectionResponse { .. }
        );
        let (transition, actor) = match resolution {
            ControlReconciliation::VerifiedSelectionResponse { reason, evidence } => {
                let phase = stored.operation.phase;
                if !matches!(
                    phase,
                    Some(ControlSendPhase::Select | ControlSendPhase::SelectWithValue)
                ) || phase.is_none_or(|phase| stored.operation.phase_mask & phase.bit() == 0)
                    || stored.operation.phase_mask
                        & (ControlSendPhase::Operate.bit() | ControlSendPhase::Cancel.bit())
                        != 0
                    || evidence.is_null()
                {
                    return Err(invalid("late selection requires its original Select grant and retained positive evidence"));
                }
                (
                    ControlTransition {
                        state: ControlOperationState::Indeterminate,
                        reason,
                        evidence: Some(serde_json::Value::Object(
                            [("lateSelection".into(), evidence)].into_iter().collect(),
                        )),
                    },
                    None,
                )
            }
            ControlReconciliation::VerifiedCompletion {
                state,
                reason,
                evidence,
            } => {
                let phase = stored.operation.phase;
                if !matches!(
                    state,
                    ControlOperationState::ProtocolSucceeded
                        | ControlOperationState::ProtocolRejected
                        | ControlOperationState::PartialProtocolCompleted
                        | ControlOperationState::FailedBeforeDispatch
                ) || evidence.is_null()
                    || !(matches!(
                        phase,
                        Some(
                            ControlSendPhase::Operate
                                | ControlSendPhase::Action
                                | ControlSendPhase::ParameterWrite
                        )
                    ) || (state == ControlOperationState::ProtocolRejected
                        && matches!(
                            phase,
                            Some(ControlSendPhase::Select | ControlSendPhase::SelectWithValue)
                        )))
                    || phase.is_none_or(|phase| stored.operation.phase_mask & phase.bit() == 0)
                {
                    return Err(invalid("late protocol result requires its original send grant and verifiable evidence"));
                }
                (
                    ControlTransition {
                        state,
                        reason,
                        evidence: Some(evidence),
                    },
                    None,
                )
            }
            ControlReconciliation::VerifiedCancelResponse { reason, evidence } => {
                if stored.operation.phase != Some(ControlSendPhase::Cancel)
                    || stored.operation.phase_mask & ControlSendPhase::Cancel.bit() == 0
                    || stored.operation.phase_mask
                        & (ControlSendPhase::Select.bit() | ControlSendPhase::SelectWithValue.bit())
                        == 0
                    || stored.operation.phase_mask & ControlSendPhase::Operate.bit() != 0
                    || evidence.is_null()
                {
                    return Err(invalid(
                        "late Cancel requires a selected control, its own grant and verifiable response",
                    ));
                }
                (
                    ControlTransition {
                        state: ControlOperationState::Cancelled,
                        reason,
                        evidence: Some(evidence),
                    },
                    None,
                )
            }
            ControlReconciliation::VerifiedRetainedOutcome { reason, evidence } => {
                if !stored.operation.binding.requires_release
                    || stored.operation.phase != Some(ControlSendPhase::Operate)
                    || stored.operation.phase_mask & ControlSendPhase::Operate.bit() == 0
                    || stored.operation.phase_mask
                        & (ControlSendPhase::Select.bit() | ControlSendPhase::SelectWithValue.bit())
                        == 0
                    || retained_state_from_evidence(&evidence).is_err()
                {
                    return Err(invalid(
                        "late Operate result cannot bypass selected release ownership",
                    ));
                }
                (
                    ControlTransition {
                        state: ControlOperationState::ReleasePendingLate,
                        reason,
                        evidence: Some(evidence),
                    },
                    None,
                )
            }
            ControlReconciliation::VerifiedReleaseResponse {
                state,
                reason,
                evidence,
            } => {
                if !stored.operation.binding.requires_release
                    || stored.operation.phase != Some(ControlSendPhase::Cancel)
                    || stored.operation.phase_mask & ControlSendPhase::Cancel.bit() == 0
                    || stored.operation.phase_mask & ControlSendPhase::Operate.bit() == 0
                    || evidence.is_null()
                    || Self::retained_outcome_state(&transaction, operation_id).await? != state
                {
                    return Err(invalid(
                        "late release differs from its retained Operate result or Cancel grant",
                    ));
                }
                (
                    ControlTransition {
                        state,
                        reason,
                        evidence: Some(evidence),
                    },
                    None,
                )
            }
            ControlReconciliation::Operator {
                principal,
                reason,
                evidence,
            } => {
                validate_text(&principal, 512, "reconciliation principal")?;
                if evidence.is_null() {
                    return Err(invalid(
                        "operator resolution requires recorded verification evidence",
                    ));
                }
                (
                    ControlTransition {
                        state: ControlOperationState::ResolvedByOperator,
                        reason,
                        evidence: Some(evidence),
                    },
                    Some(principal),
                )
            }
        };
        let valid_selection_note = selection_note
            && stored.operation.state == ControlOperationState::Indeterminate
            && transition.state == ControlOperationState::Indeterminate;
        if !matches!(
            stored.operation.state,
            ControlOperationState::Indeterminate | ControlOperationState::ReleasePendingLate
        ) || (!valid_selection_note
            && !stored.operation.state.permits_transition(
                stored.operation.phase,
                stored.operation.phase_mask,
                transition.state,
                stored.operation.binding.requires_termination,
                stored.operation.binding.requires_release,
            ))
        {
            return Err(transition_error(&stored.operation, transition.state));
        }
        append(
            &transaction,
            &stored,
            transition,
            actor,
            stored.operation.phase,
            Utc::now(),
            receiving,
        )
        .await?;
        let operation = required(&transaction, operation_id).await?.operation;
        transaction.commit().await?;
        Ok(operation)
    }

    pub async fn retained_outcome_state<C: ConnectionTrait>(
        db: &C,
        operation_id: Uuid,
    ) -> Result<ControlOperationState, ControlError> {
        let row = db
            .query_one_raw(statement(
                "SELECT evidence FROM control_operation_event WHERE operation_id=? AND state IN ('releasePending','releasePendingLate') ORDER BY sequence DESC LIMIT 1",
                vec![operation_id.to_string().into()],
            ))
            .await?
            .ok_or_else(|| invalid("control selection has no retained Operate result"))?;
        let evidence: JsonValue = serde_json::from_str(&row.try_get::<String>("", "evidence")?)?;
        retained_state_from_evidence(&evidence)
    }

    pub async fn has_unresolved_channel<C: ConnectionTrait>(
        db: &C,
        channel_id: i32,
    ) -> Result<bool, ControlError> {
        Ok(db
            .query_one_raw(statement(
                "SELECT operation_id FROM control_operation_occupancy WHERE channel_id=? LIMIT 1",
                vec![channel_id.into()],
            ))
            .await?
            .is_some())
    }
}

pub(crate) async fn begin_write(
    db: &DatabaseConnection,
) -> Result<DatabaseTransaction, ControlError> {
    if db.get_database_backend() != DatabaseBackend::Sqlite {
        return Err(invalid("durable controls require SQLite"));
    }
    let transaction = db.begin().await?;
    // Acquire SQLite's write lock before any snapshot read, preventing read-then-upgrade races.
    let result = transaction.execute_raw(statement("UPDATE control_operation_capacity SET used_operations=used_operations WHERE singleton=1", vec![])).await?;
    if result.rows_affected() != 1 {
        return Err(invalid("durable capacity row is missing"));
    }
    Ok(transaction)
}

async fn load<C: ConnectionTrait>(
    db: &C,
    id: Uuid,
) -> Result<Option<StoredOperation>, ControlError> {
    db.query_one_raw(statement(
        "SELECT * FROM control_operation WHERE operation_id=?",
        vec![id.to_string().into()],
    ))
    .await?
    .map(operation_from_row)
    .transpose()
}

async fn required<C: ConnectionTrait>(db: &C, id: Uuid) -> Result<StoredOperation, ControlError> {
    load(db, id).await?.ok_or(ControlError::Missing(id))
}

fn compare_stage(
    operation: &ControlOperation,
    state: ControlOperationState,
    phase: Option<ControlSendPhase>,
) -> Result<(), ControlError> {
    if operation.state != state || operation.phase != phase {
        return Err(ControlError::StateConflict {
            operation_id: operation.operation_id,
            expected_state: state,
            expected_phase: phase,
            actual_state: operation.state,
            actual_phase: operation.phase,
        });
    }
    Ok(())
}

fn transition_error(
    operation: &ControlOperation,
    requested: ControlOperationState,
) -> ControlError {
    ControlError::InvalidTransition {
        operation_id: operation.operation_id,
        state: operation.state,
        phase: operation.phase,
        requested,
    }
}

async fn append(
    db: &DatabaseTransaction,
    stored: &StoredOperation,
    transition: ControlTransition,
    actor: Option<String>,
    phase: Option<ControlSendPhase>,
    recorded_at: DateTime<Utc>,
    receiving: &Shared<DataLease>,
) -> Result<(), ControlError> {
    let previous_state = (stored.operation.event_count > 0).then_some(stored.operation.state);
    let phase_mask = if transition.state == ControlOperationState::Dispatching {
        stored.operation.phase_mask
            | phase
                .ok_or_else(|| invalid("dispatch event has no phase"))?
                .bit()
    } else {
        stored.operation.phase_mask
    };
    encoded_size(&transition.reason, stored.max_event_bytes)?;
    let reason = transition.reason.trim();
    if reason.is_empty() {
        return Err(invalid("control audit reason cannot be empty"));
    }
    let evidence = transition
        .evidence
        .as_ref()
        .map(|value| {
            JsonLimits {
                max_bytes: stored.max_event_bytes,
                max_depth: stored.max_json_depth,
                max_nodes: stored.max_json_nodes,
            }
            .canonical(value, receiving)
        })
        .transpose()?;
    let parsed = match evidence.as_ref() {
        Some(value) => json_copy::parse(receiving, value)?.map(Some),
        None => BackingOwner::new(None, ByteLease::new(receiving.budget().clone())),
    };
    let reason = receiving
        .budget()
        .format(format_args!("{reason}"))
        .map_err(|_| ControlError::ReceivingCapacity)?;
    reason.consume(|reason| async {
        parsed.consume(|parsed| async {
    let event = ControlOperationEvent {
        operation_id: stored.operation.operation_id,
        sequence: stored
            .operation
            .event_count
            .checked_add(1)
            .ok_or(ControlError::AuditReservationExhausted)?,
        completion_fingerprint: None,
        cancellation: None,
        previous_state,
        state: transition.state,
        phase,
        actor,
        reason,
        evidence: parsed,
        recorded_at,
    };
    let encoded_bytes = encoded_size(&event, stored.max_event_bytes)?;
    if event.sequence > stored.max_events || encoded_bytes > stored.remaining_bytes {
        return Err(ControlError::AuditReservationExhausted);
    }
    let mut args = AuditArguments::new(receiving)?;
    args.display(format_args!("{}", event.operation_id))?;
    args.long(integer(event.sequence)?)?;
    match event.previous_state {
        Some(state) => args.display(format_args!("{state}"))?,
        None => args.nullable_text(None)?,
    }
    args.display(format_args!("{}", event.state))?;
    match event.phase {
        Some(phase) => args.display(format_args!("{phase}"))?,
        None => args.nullable_text(None)?,
    }
    args.int(i32::from(phase_mask))?;
    match event.actor {
        Some(actor) => args.text(&actor)?,
        None => args.nullable_text(None)?,
    }
    args.text(&event.reason)?;
    match evidence {
        Some(evidence) => args.retained(evidence)?,
        None => args.nullable_text(None)?,
    }
    args.timestamp(event.recorded_at)?;
    args.long(integer(encoded_bytes)?)?;
    args.execute(db, "INSERT INTO control_operation_event(operation_id,sequence,previous_state,state,phase,phase_mask,actor,reason,evidence,recorded_at,encoded_bytes) VALUES(?,?,?,?,?,?,?,?,?,?,?)").await?;
    Ok(())
        }).await
    }).await
}

fn operation_from_row(row: QueryResult) -> Result<StoredOperation, ControlError> {
    let operation = ControlOperation {
        operation_id: uuid(&row.try_get::<String>("", "operation_id")?)?,
        principal: row.try_get("", "principal")?,
        scope: row.try_get("", "scope")?,
        idempotency_key: row.try_get("", "idempotency_key")?,
        client_request: serde_json::from_str(&row.try_get::<String>("", "client_request")?)?,
        fingerprint: row.try_get("", "fingerprint")?,
        completion_fingerprint: row.try_get("", "completion_fingerprint")?,
        cancellation: row
            .try_get::<Option<String>>("", "cancellation_json")?
            .map(|value| serde_json::from_str(&value))
            .transpose()?,
        target_snapshot: serde_json::from_str(&row.try_get::<String>("", "target_snapshot")?)?,
        channel_id: row.try_get("", "channel_id")?,
        device_id: row.try_get("", "device_id")?,
        authority_binding_revision: positive(row.try_get("", "authority_binding_revision")?)?,
        binding: serde_json::from_str::<ControlBinding>(
            &row.try_get::<String>("", "binding_json")?,
        )?
        .normalize(
            usize::try_from(positive(row.try_get("", "max_footprints")?)?)
                .map_err(|_| invalid("invalid stored footprint limit"))?,
            usize::try_from(positive(row.try_get("", "max_binding_bytes")?)?)
                .map_err(|_| invalid("invalid stored binding limit"))?,
        )?,
        configuration_revision: positive(row.try_get("", "configuration_revision")?)?,
        deadline: row.try_get("", "deadline")?,
        state: row
            .try_get::<String>("", "state")?
            .parse()
            .map_err(|error: serde::de::value::Error| DbErr::Type(error.to_string()))?,
        phase: row
            .try_get::<Option<String>>("", "phase")?
            .map(|value| value.parse())
            .transpose()
            .map_err(|error: serde::de::value::Error| DbErr::Type(error.to_string()))?,
        phase_mask: u8::try_from(row.try_get::<i32>("", "phase_mask")?)
            .map_err(|_| invalid("invalid stored phase mask"))?,
        event_count: nonnegative(row.try_get("", "event_count")?)?,
        created_at: row.try_get("", "created_at")?,
        updated_at: row.try_get("", "updated_at")?,
    };
    Ok(StoredOperation {
        operation,
        max_events: positive(row.try_get("", "max_events")?)?,
        max_event_bytes: positive(row.try_get("", "max_event_bytes")?)?,
        remaining_bytes: nonnegative(row.try_get("", "remaining_bytes")?)?,
        max_request_bytes: positive(row.try_get("", "max_request_bytes")?)?,
        max_json_depth: usize::try_from(positive(row.try_get("", "max_json_depth")?)?)
            .map_err(|_| invalid("invalid stored JSON depth"))?,
        max_json_nodes: usize::try_from(positive(row.try_get("", "max_json_nodes")?)?)
            .map_err(|_| invalid("invalid stored JSON nodes"))?,
    })
}

fn event_from_row(row: QueryResult) -> Result<ControlOperationEvent, ControlError> {
    Ok(ControlOperationEvent {
        operation_id: uuid(&row.try_get::<String>("", "operation_id")?)?,
        sequence: positive(row.try_get("", "sequence")?)?,
        completion_fingerprint: row.try_get("", "completion_fingerprint")?,
        cancellation: row
            .try_get::<Option<String>>("", "cancellation_json")?
            .map(|value| serde_json::from_str(&value))
            .transpose()?,
        previous_state: row
            .try_get::<Option<String>>("", "previous_state")?
            .map(|value| value.parse())
            .transpose()
            .map_err(|error: serde::de::value::Error| DbErr::Type(error.to_string()))?,
        state: row
            .try_get::<String>("", "state")?
            .parse()
            .map_err(|error: serde::de::value::Error| DbErr::Type(error.to_string()))?,
        phase: row
            .try_get::<Option<String>>("", "phase")?
            .map(|value| value.parse())
            .transpose()
            .map_err(|error: serde::de::value::Error| DbErr::Type(error.to_string()))?,
        actor: row.try_get("", "actor")?,
        reason: row.try_get("", "reason")?,
        evidence: row
            .try_get::<Option<String>>("", "evidence")?
            .map(|value| serde_json::from_str(&value))
            .transpose()?,
        recorded_at: row.try_get("", "recorded_at")?,
    })
}

fn retained_state_from_evidence(
    evidence: &JsonValue,
) -> Result<ControlOperationState, ControlError> {
    let outcome: ControlOutcome = serde_json::from_value(
        evidence
            .get("operateOutcome")
            .cloned()
            .ok_or_else(|| invalid("retained result lacks its Operate outcome"))?,
    )?;
    match outcome {
        ControlOutcome::ServiceAccepted {
            response: Some(response),
        } if !response.is_null() => Ok(ControlOperationState::ServiceAccepted),
        ControlOutcome::ProtocolSucceeded { evidence, .. } if !evidence.is_null() => {
            Ok(ControlOperationState::ProtocolSucceeded)
        }
        ControlOutcome::ProtocolRejected { evidence } if !evidence.is_null() => {
            Ok(ControlOperationState::ProtocolRejected)
        }
        _ => Err(invalid(
            "retained control result is not a verified Operate outcome",
        )),
    }
}

pub(crate) fn statement(sql: &str, values: Vec<Value>) -> Statement {
    Statement::from_sql_and_values(DatabaseBackend::Sqlite, sql, values)
}
pub(crate) fn invalid(reason: &str) -> ControlError {
    ControlError::InvalidInput(reason.into())
}
pub(crate) fn uuid(value: &str) -> Result<Uuid, ControlError> {
    Uuid::parse_str(value).map_err(|_| invalid("invalid stored operation UUID"))
}
pub(crate) fn integer(value: u64) -> Result<i64, ControlError> {
    i64::try_from(value).map_err(|_| invalid("control integer exceeds SQLite signed range"))
}
pub(crate) fn nonnegative(value: i64) -> Result<u64, ControlError> {
    u64::try_from(value).map_err(|_| invalid("negative persisted control counter"))
}
pub(crate) fn positive(value: i64) -> Result<u64, ControlError> {
    nonnegative(value).and_then(|value| {
        if value > 0 {
            Ok(value)
        } else {
            Err(invalid("zero persisted control counter"))
        }
    })
}

pub(crate) fn validate_limits(limits: &ControlCapacity) -> Result<(), ControlError> {
    if limits.max_operations == 0
        || limits.max_bytes == 0
        || limits.max_event_bytes == 0
        || limits.max_footprints == 0
        || limits.max_footprints > i32::MAX as usize
        || limits.max_binding_bytes == 0
        || limits.max_binding_bytes > limits.max_bytes
        || limits.max_binding_bytes > usize::MAX as u64
        || limits.max_request_bytes == 0
        || limits.max_request_bytes > limits.max_bytes
        || !(1..=64).contains(&limits.max_json_depth)
        || limits.max_json_nodes == 0
        || limits.max_json_nodes > i64::MAX as usize - 8
        || limits.max_event_bytes > limits.max_bytes
        || limits.max_operations > i64::MAX as u64
        || limits.max_bytes > i64::MAX as u64
    {
        return Err(invalid(
            "control limits must be positive, event bytes <= total bytes, and fit SQLite integers",
        ));
    }
    Ok(())
}

pub(crate) fn validate_text(value: &str, maximum: usize, name: &str) -> Result<(), ControlError> {
    if value.trim().is_empty() || value.len() > maximum || value.chars().any(char::is_control) {
        return Err(ControlError::InvalidInput(format!(
            "{name} must contain 1..={maximum} UTF-8 bytes without control characters"
        )));
    }
    Ok(())
}

/// One validation contract for registration, fingerprint comparison and body-free recovery.
fn validate_identity(
    principal: &str,
    scope: &str,
    key: &str,
    limits: &ControlCapacity,
) -> Result<(), ControlError> {
    validate_limits(limits)?;
    validate_text(principal, 512, "principal")?;
    validate_text(scope, 256, "scope")?;
    validate_text(key, 256, "idempotency key")?;
    Ok(())
}

/// Canonical client text and its matching digest retain independent original-domain ownership.
struct IdentityFingerprint {
    /// Canonical request text retained independently until its consumer finishes.
    client_request: BackingOwner<String, ByteLease>,
    /// Digest text retained independently across the native replay lookup.
    fingerprint: BackingOwner<String, ByteLease>,
}

impl IdentityFingerprint {
    /// Preserve the original native algorithm shared by replay reads and registration.
    fn receive(
        principal: &str,
        scope: &str,
        key: &str,
        client_request: &JsonValue,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ControlError> {
        history::received_identity_validation(principal, scope, key, limits, receiving)?;
        if !client_request.is_object() {
            return Err(ControlError::InvalidInput(
                receiving
                    .format(format_args!("canonical client request must be an object"))
                    .map_err(|_| ControlError::ReceivingCapacity)?,
            ));
        }
        let canonical = JsonLimits::from(limits).canonical(client_request, receiving)?;
        let parsed = json_copy::parse(receiving, &canonical)?;
        let identity = json_copy::fields(
            receiving,
            &[
                ("principal", Source::Text(principal)),
                ("scope", Source::Text(scope)),
                ("idempotencyKey", Source::Text(key)),
                ("clientRequest", Source::Value(&parsed)),
            ],
        )?;
        drop(parsed);
        let header = json_copy::fields(
            receiving,
            &[
                ("principal", Source::Text(principal)),
                ("scope", Source::Text(scope)),
                ("idempotencyKey", Source::Text(key)),
                ("clientRequest", Source::Value(&JsonValue::Null)),
            ],
        )?;
        // Keep the original null-header four-byte allowance and its native escaping count.
        let identity_limit =
            match (canonical.len() as u64).checked_add(encoded_size(&*header, u64::MAX)?) {
                Some(value) => value,
                None => {
                    return Err(ControlError::InvalidInput(
                        receiving
                            .format(format_args!("identity byte limit overflow"))
                            .map_err(|_| ControlError::ReceivingCapacity)?,
                    ))
                }
            };
        let encoded = JsonLimits {
            max_bytes: identity_limit,
            max_depth: limits.max_json_depth + 1,
            max_nodes: limits.max_json_nodes + 8,
        }
        .canonical(&identity, receiving)?;
        let mut hex_credit = receiving
            .budget()
            .reserve(64)
            .ok_or(ControlError::ReceivingCapacity)?;
        let fingerprint = hex::encode(Sha256::digest(encoded.as_bytes()));
        if !hex_credit.shrink_to(fingerprint.capacity()) {
            drop(fingerprint);
            return Err(ControlError::ReceivingCapacity);
        }
        Ok(Self {
            client_request: canonical,
            fingerprint: BackingOwner::new(fingerprint, hex_credit),
        })
    }
}

pub(crate) fn canonical_json(
    value: &JsonValue,
    maximum: u64,
    max_depth: usize,
    max_nodes: usize,
) -> Result<String, ControlError> {
    fn normalize(
        value: &JsonValue,
        depth: usize,
        nodes: &mut u64,
    ) -> Result<JsonValue, ControlError> {
        if depth == 0 || *nodes == 0 {
            return Err(invalid("control JSON exceeds depth or node-work budget"));
        }
        *nodes -= 1;
        Ok(match value {
            JsonValue::Object(values) => {
                let mut keys = values.keys().collect::<Vec<_>>();
                keys.sort_unstable();
                let mut map = serde_json::Map::new();
                for key in keys {
                    map.insert(key.clone(), normalize(&values[key], depth - 1, nodes)?);
                }
                JsonValue::Object(map)
            }
            JsonValue::Array(values) => JsonValue::Array(
                values
                    .iter()
                    .map(|value| normalize(value, depth - 1, nodes))
                    .collect::<Result<_, _>>()?,
            ),
            scalar => scalar.clone(),
        })
    }
    fn validate_work(value: &JsonValue, depth: usize, nodes: &mut u64) -> Result<(), ControlError> {
        if depth == 0 || *nodes == 0 {
            return Err(invalid("control JSON exceeds depth or node-work budget"));
        }
        *nodes -= 1;
        match value {
            JsonValue::Array(values) => {
                for value in values {
                    validate_work(value, depth - 1, nodes)?;
                }
            }
            JsonValue::Object(values) => {
                for value in values.values() {
                    validate_work(value, depth - 1, nodes)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    let mut nodes = max_nodes as u64;
    validate_work(value, max_depth, &mut nodes)?;
    // Count before allocating normalized strings/containers; JSON numbers cannot contain NaN.
    encoded_size(value, maximum)?;
    let mut nodes = max_nodes as u64;
    let normalized = normalize(value, max_depth, &mut nodes)?;
    Ok(serde_json::to_string(&normalized)?)
}

struct Counter {
    used: u64,
    maximum: u64,
}
impl Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.used = self
            .used
            .checked_add(bytes.len() as u64)
            .filter(|used| *used <= self.maximum)
            .ok_or_else(|| io::Error::other("control encoded payload limit exceeded"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn encoded_size(value: &impl Serialize, maximum: u64) -> Result<u64, ControlError> {
    let mut counter = Counter { used: 0, maximum };
    serde_json::to_writer(&mut counter, value).map_err(|error| {
        ControlError::InvalidInput(format!("control encoded payload rejected: {error}"))
    })?;
    Ok(counter.used)
}

/// Preserve operational conflicts and validation failures at every host/API entry point.
impl From<ControlError> for ng_gateway_error::NGError {
    fn from(error: ControlError) -> Self {
        if matches!(error, ControlError::ReceivingCapacity) {
            return Self::DataAdmission;
        }
        if let ControlError::Authorization(auth) = error {
            return Self::Authentication(auth);
        }
        match &error {
            ControlError::IdempotencyConflict
            | ControlError::CompletionEvidenceConflict(_)
            | ControlError::OperationIdConflict(_)
            | ControlError::TargetBusy { .. }
            | ControlError::StateConflict { .. }
            | ControlError::EngineeringConflict { .. }
            | ControlError::AuthorityFrozen { .. }
            | ControlError::MixedProtocolScopeRequired(_) => {
                Self::ConfigurationConflict(error.to_string())
            }
            ControlError::CancellationUnavailable(_) => {
                Self::ConfigurationConflict(error.to_string())
            }
            ControlError::CapacityExhausted | ControlError::AuditReservationExhausted => {
                Self::ResourceExhausted(error.to_string())
            }
            ControlError::Database(_) => Self::Error(error.to_string()),
            _ => Self::ConfigurationError(error.to_string()),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/control_operation/json_copy.rs"]
mod json_copy_tests;
