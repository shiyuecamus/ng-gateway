//! Typed control mutations run exclusively under the installed durable writer.

use super::*;
use crate::{
    auth_identity::AuthIdentityRepository,
    native_text::{self, TextError},
};
use ng_gateway_domain::{authentication::SessionProof, error::auth::AuthError};
use sea_orm::TryGetError;
use serde_json::Value;

pub(super) struct GrantDispatch {
    pub(super) operation_id: Uuid,
    pub(super) expected_state: ControlOperationState,
    pub(super) expected_phase: Option<ControlSendPhase>,
    pub(super) phase: ControlSendPhase,
    pub(super) dispatch: Dispatch,
    pub(super) receiving: Shared<DataLease>,
}

#[async_trait]
impl WriteCommand for GrantDispatch {
    type Output = ControlOperation;
    type Error = ControlError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<Self::Output, Self::Error> {
        let Self {
            operation_id,
            expected_state,
            expected_phase,
            phase,
            dispatch:
                Dispatch {
                    authorization,
                    baselines,
                },
            receiving,
        } = self;
        let receiving = &receiving;
        let transaction = begin_write(db).await?;
        let result: Result<_, ControlError> = async {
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
        feedback::enroll(&transaction,operation_id,phase,baselines).await?;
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

        Ok(operation)
        }.await;
        commit.conclude(transaction, result).await
    }
}

pub(super) struct RequestCancellation {
    pub(super) operation_id: Uuid,
    pub(super) request: BackingOwner<CancelControlRequest, ByteLease>,
    pub(super) proof: SessionProof,
    pub(super) user_id: i32,
    pub(super) policy_revision: i64,
    pub(super) receiving: Shared<DataLease>,
}

#[async_trait]
impl WriteCommand for RequestCancellation {
    type Output = ControlOperation;
    type Error = ControlError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<Self::Output, Self::Error> {
        let Self {
            operation_id,
            request,
            proof,
            user_id,
            policy_revision,
            receiving,
        } = self;
        let receiving = &receiving;

        let transaction = begin_write(db).await?;
        let result: Result<_, ControlError> = async {
        AuthIdentityRepository::validate_session(&transaction, proof, policy_revision).await?;
        let stored = required(&transaction, operation_id).await?;
        let operation = &stored.operation;
        let actor = format!("user:{user_id}");
        if operation.principal != actor {
            return Err(AuthError::Forbidden.into());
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

        Ok(result)
        }.await;
        commit.conclude(transaction, result).await
    }
}

pub(super) struct RecordTransition {
    pub(super) operation_id: Uuid,
    pub(super) expected_state: ControlOperationState,
    pub(super) expected_phase: Option<ControlSendPhase>,
    pub(super) transition: ControlTransition,
    pub(super) receiving: Shared<DataLease>,
}

#[async_trait]
impl WriteCommand for RecordTransition {
    type Output = ControlOperation;
    type Error = ControlError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<Self::Output, Self::Error> {
        let Self {
            operation_id,
            expected_state,
            expected_phase,
            transition,
            receiving,
        } = self;
        let receiving = &receiving;
        let transaction = begin_write(db).await?;
        let result: Result<_, ControlError> = async {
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

            Ok(operation)
        }
        .await;
        commit.conclude(transaction, result).await
    }
}

pub(super) struct RecordCompletion {
    pub(super) operation_id: Uuid,
    pub(super) evidence: JsonValue,
    pub(super) receiving: Shared<DataLease>,
}

#[async_trait]
impl WriteCommand for RecordCompletion {
    type Output = ControlOperation;
    type Error = ControlError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<Self::Output, Self::Error> {
        let Self {
            operation_id,
            evidence,
            receiving,
        } = self;
        let receiving = &receiving;
        if evidence.is_null() {
            return Err(invalid("driver completion evidence cannot be null"));
        }
        let transaction = begin_write(db).await?;
        let result: Result<_, ControlError> = async {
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
                let text = native_text::text(&recorded, "evidence")
                    .map_err(|error| match error {
                        TextError::Database(error) => {
                            ControlError::Database(error)
                        }
                        TextError::Capacity => ControlError::ReceivingCapacity,
                    })?
                    .ok_or_else(|| {
                        DbErr::from(TryGetError::Null("\"evidence\"".into()))
                    })?;
                text != canonical.as_str()
            } {
                return Err(ControlError::CompletionEvidenceConflict(operation_id));
            }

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

        Ok(operation)
        }).await
        }).await
        }.await;
        commit.conclude(transaction, result).await
    }
}

pub(super) struct Reconcile {
    pub(super) operation_id: Uuid,
    pub(super) resolution: ControlReconciliation,
    pub(super) receiving: Shared<DataLease>,
}

#[async_trait]
impl WriteCommand for Reconcile {
    type Output = ControlOperation;
    type Error = ControlError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<Self::Output, Self::Error> {
        let Self {
            operation_id,
            resolution,
            receiving,
        } = self;
        let receiving = &receiving;
        let transaction = begin_write(db).await?;
        let result: Result<_, ControlError> = async {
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
                        evidence: Some(Value::Object(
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
                    || SqliteControlOperations::retained_outcome_on(&transaction, operation_id)
                        .await?
                        != state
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

        Ok(operation)
        }.await;
        commit.conclude(transaction, result).await
    }
}
