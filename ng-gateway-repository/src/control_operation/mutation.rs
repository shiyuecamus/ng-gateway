//! Typed control mutations run exclusively under the installed durable writer.

use super::*;
use crate::{
    auth_identity::AuthIdentityRepository,
    native_text::{self, TextError},
};
use ng_gateway_domain::{authentication::SessionProof, error::auth::AuthError};
use sea_orm::TryGetError;
use serde_json::Value;
use uuid::Uuid;

pub(super) struct GrantDispatch {
    pub(super) operation_id: OperationId,
    pub(super) expected_state: ControlOperationState,
    pub(super) expected_phase: Option<ControlSendPhase>,
    pub(super) phase: ControlSendPhase,
    pub(super) dispatch: Dispatch,
    pub(super) receiving: Shared<DataLease>,
}

#[async_trait]
impl WriteCommand for GrantDispatch {
    type Output = OperationStage;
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
        let (stored, grant) = Journal::dispatch(&transaction, operation_id).await?;
        compare_stage(&stored.operation, expected_state, expected_phase)?;
        if let Some(witness) = authorization {
            if grant.principal != format!("user:{}", witness.user_id) {
                return Err(invalid("dispatch user differs from registered principal"));
            }
            if grant.credential.map(i64::from) != Some(witness.credential_generation) {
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
        } else if !grant.principal.starts_with("app:") {
            return Err(invalid(
                "user control requires a current authorization witness",
            ));
        }
        ControlAuthorityRepository::validate_for_operation(
            &transaction,
            grant.channel,
            grant.device,
            grant.authority,
            grant.revision,
            &JsonLimits {
                max_bytes: grant.max_request_bytes,
                max_depth: stored.max_json_depth,
                max_nodes: stored.max_json_nodes,
            },
            receiving,
        )
        .await?;
        let operation = &stored.operation;
        if operation.cancellation_requested && phase != ControlSendPhase::Cancel {
            return Err(ControlError::CancellationUnavailable(operation_id));
        }
        if grant.deadline <= Utc::now() {
            return Err(invalid("control deadline expired before dispatch grant"));
        }
        if !operation.state.permits_dispatch(
            operation.phase,
            operation.phase_mask,
            phase,
            operation.requires_release,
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
        stored.committed(&transaction).await
        }.await;
        commit.conclude(transaction, result).await
    }
}

/// Match the original sorted JSON object without materializing a Value graph.
/// The public control DTO retains its original field order.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CancellationDocument<'a> {
    idempotency_key: &'a str,
    principal: &'a str,
    reason: &'a str,
    request_id: Uuid,
    requested_at: DateTime<Utc>,
}

impl<'a> From<&'a ControlCancellation> for CancellationDocument<'a> {
    fn from(value: &'a ControlCancellation) -> Self {
        let ControlCancellation {
            request_id,
            principal,
            idempotency_key,
            reason,
            requested_at,
        } = value;
        Self {
            idempotency_key: idempotency_key.as_ref(),
            principal,
            reason,
            request_id: *request_id,
            requested_at: *requested_at,
        }
    }
}

impl Journal {
    /// Both mutable and immutable records must agree before the caller can
    /// reuse its checked resolution. The insert trigger owns the final state.
    async fn accept_cancellation(
        &self,
        transaction: &DatabaseTransaction,
        cancellation: &ControlCancellation,
        next: ControlOperationState,
        receiving: &Shared<DataLease>,
    ) -> Result<OperationStage, ControlError> {
        let operation = &self.operation;
        let operation_id = operation.operation_id;
        let (original, _) = snapshot::encode(
            &CancellationDocument::from(cancellation),
            &JsonLimits {
                max_bytes: self.max_event_bytes,
                max_depth: self.max_json_depth,
                max_nodes: self.max_json_nodes,
            },
            receiving.budget(),
        )?;
        let event=ControlOperationEvent {
            operation_id,
            sequence:operation.event_count.checked_add(1).ok_or(ControlError::AuditReservationExhausted)?,
            completion_fingerprint:None,
            cancellation:None,
            previous_state:Some(operation.state),
            state:next,
            phase:operation.phase,
            actor:Some(cancellation.principal.clone()),
            reason:"Operator cancellation accepted before Operate; selected controls retain occupancy until correlated Cancel confirmation".into(),
            evidence:None,
            recorded_at:cancellation.requested_at,
        };
        let encoded_bytes = self.cancellation_bytes(&event, original.len())?;
        let mut args = AuditArguments::new(receiving)?;
        args.display(format_args!("{operation_id}"))?;
        args.long(integer(event.sequence)?)?;
        args.display(format_args!("{}", operation.state))?;
        args.display(format_args!("{next}"))?;
        match operation.phase {
            Some(phase) => args.display(format_args!("{phase}"))?,
            None => args.nullable_text(None)?,
        }
        args.int(i32::from(operation.phase_mask))?;
        args.text(&cancellation.principal)?;
        args.text(&event.reason)?;
        args.retained(original)?;
        args.timestamp(event.recorded_at)?;
        args.long(integer(encoded_bytes)?)?;
        let changed=args.execute(transaction,"INSERT INTO control_operation_event(operation_id,sequence,previous_state,state,phase,phase_mask,actor,reason,evidence,cancellation_json,recorded_at,encoded_bytes) VALUES(?,?,?,?,?,?,?,?,NULL,?,?,?)").await?;
        if changed != 1 {
            return Err(ControlError::AuditReservationExhausted);
        }
        self.committed_cancellation(transaction, cancellation.request_id)
            .await
    }

    fn cancellation_bytes(
        &self,
        event: &ControlOperationEvent,
        len: usize,
    ) -> Result<u64, ControlError> {
        // Count the immutable event once, then charge the trigger's retained row copy.
        let bytes = encoded_size(event, self.max_event_bytes)?
            .checked_sub(b"null".len() as u64)
            .and_then(|header| header.checked_add(len as u64))
            .filter(|size| *size <= self.max_event_bytes)
            .ok_or_else(|| {
                invalid("control encoded payload rejected: control encoded payload limit exceeded")
            })?
            .checked_add(len as u64)
            .ok_or(ControlError::AuditReservationExhausted)?;
        if event.sequence > self.max_events
            || bytes > self.max_event_bytes
            || bytes > self.remaining_bytes.saturating_sub(self.max_event_bytes)
        {
            return Err(ControlError::AuditReservationExhausted);
        }
        Ok(bytes)
    }
}

pub(super) struct RequestCancellation {
    pub(super) operation_id: OperationId,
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
            vec![actor.clone().into(),request.idempotency_key.as_ref().into()],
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
            (&operation.binding).into(),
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
            principal: actor,
            idempotency_key: request.idempotency_key.clone(),
            reason: request.reason.clone(),
            requested_at: now,
        };
        let state = if operation.state == ControlOperationState::Registered {
            ControlOperationState::Cancelled
        } else {
            operation.state
        };
        let journal=Journal::from(&stored);
        let stage=journal.accept_cancellation(&transaction,&cancellation,state,receiving).await?;
        let mut result=stored.operation;
        result.cancellation=Some(cancellation);
        result.state=state;
        result.event_count=stage.event_count;
        result.updated_at=now;
        if OperationStage::from(&result)!=stage {
            return Err(ControlError::AuditReservationExhausted);
        }
        Ok(result)
        }.await;
        commit.conclude(transaction, result).await
    }
}

pub(super) struct RecordTransition {
    pub(super) retained: Option<ControlOperationState>,
    pub(super) operation_id: OperationId,
    pub(super) expected_state: ControlOperationState,
    pub(super) expected_phase: Option<ControlSendPhase>,
    pub(super) transition: ControlTransition,
    pub(super) receiving: Shared<DataLease>,
}

#[async_trait]
impl WriteCommand for RecordTransition {
    type Output = OperationStage;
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
            retained,
            transition,
            receiving,
        } = self;
        let receiving = &receiving;
        let transaction = begin_write(db).await?;
        let result: Result<_, ControlError> = async {
            let stored = Journal::read(&transaction, operation_id).await?;
            compare_stage(&stored.operation, expected_state, expected_phase)?;
            if let Some(terminal) = retained {
                let operation = &stored.operation;
                if !operation.requires_release
                    || operation.phase != Some(ControlSendPhase::Operate)
                    || operation.phase_mask & ControlSendPhase::Operate.bit() == 0
                    || operation.phase_mask
                        & (ControlSendPhase::Select.bit() | ControlSendPhase::SelectWithValue.bit())
                        == 0
                    || (operation.requires_termination
                        && terminal == ControlOperationState::ServiceAccepted)
                    || (!operation.requires_termination
                        && terminal == ControlOperationState::ProtocolSucceeded)
                {
                    return Err(invalid(
                        "Operate result differs from selected release ownership",
                    ));
                }
            }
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
            if (stored.operation.state == ControlOperationState::Indeterminate
                && retained.is_none())
                || !stored.operation.state.permits_transition(
                    stored.operation.phase,
                    stored.operation.phase_mask,
                    transition.state,
                    stored.operation.requires_termination,
                    stored.operation.requires_release,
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
            stored.committed(&transaction).await
        }
        .await;
        commit.conclude(transaction, result).await
    }
}

pub(super) struct RecordCompletion(pub(super) Shared<CompletionInput>);

impl CompletionInput {
    /// Only the single SQLite writer reaches this point. The cached encoding
    /// never authorizes a changed quota, state or operation.
    fn seal(&self, limits: JsonLimits) -> Result<&CompletionEncoding, ControlError> {
        if let Some(sealed) = self.encoding.get() {
            if sealed.limits != limits {
                return Err(ControlError::AuditReservationExhausted);
            }
            return Ok(sealed);
        }
        let canonical = limits.canonical(&self.evidence, &self.receiving)?;
        let fingerprint =
            CompletionFingerprint::from(<[u8; 32]>::from(Sha256::digest(canonical.as_bytes())));
        self.encoding
            .set(CompletionEncoding {
                limits,
                canonical,
                fingerprint,
            })
            .map_err(|_| ControlError::AuditReservationExhausted)?;
        self.encoding
            .get()
            .ok_or(ControlError::AuditReservationExhausted)
    }
}

#[async_trait]
impl WriteCommand for RecordCompletion {
    type Output = OperationStage;
    type Error = ControlError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<Self::Output, Self::Error> {
        let input = self.0;
        let operation_id = input.operation_id;
        let receiving = &input.receiving;
        if input.evidence.is_null() {
            return Err(invalid("driver completion evidence cannot be null"));
        }
        let transaction = begin_write(db).await?;
        let result: Result<_, ControlError> = async {
        let stored = Journal::read(&transaction, operation_id).await?;
        let sealed = input.seal(JsonLimits {
            max_bytes: stored.max_event_bytes,
            max_depth: stored.max_json_depth,
            max_nodes: stored.max_json_nodes,
        })?;
        let canonical=&sealed.canonical;
        let fingerprint=sealed.fingerprint;
        if let Some(previous) = &stored.operation.completion_fingerprint {
            let recorded = transaction.query_one_raw(statement(
                "SELECT evidence FROM control_operation_event WHERE operation_id=? AND completion_fingerprint IS NOT NULL",
                vec![operation_id.to_string().into()],
            )).await?.ok_or(ControlError::AuditReservationExhausted)?;
            if *previous != fingerprint || {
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
        let event = ControlOperationEvent {
            operation_id,
            sequence: stored
                .operation
                .event_count
                .checked_add(1)
                .ok_or(ControlError::AuditReservationExhausted)?,
            cancellation: None,
            completion_fingerprint: Some(fingerprint),
            previous_state: Some(stored.operation.state),
            state: stored.operation.state,
            phase: stored.operation.phase,
            actor: None,
            reason:
                ControlOperationEvent::COMPLETION_REASON.into(),
            evidence: None,
            recorded_at: Utc::now(),
        };
        // The event serializes an absent evidence field as JSON null. Account
        // for the exact canonical bytes replacing it, without serializing a
        // second copy of the report on every retry.
        let encoded_bytes = encoded_size(&event, stored.max_event_bytes)?
            .checked_sub(b"null".len() as u64)
            .and_then(|header| header.checked_add(canonical.len() as u64))
            .filter(|size| *size <= stored.max_event_bytes)
            .ok_or_else(|| invalid("control encoded payload rejected: control encoded payload limit exceeded"))?;
        if event.sequence > stored.max_events || stored.remaining_bytes < stored.max_event_bytes {
            return Err(ControlError::AuditReservationExhausted);
        }
        let mut args = AuditArguments::new(receiving)?;
        args.display(format_args!("{operation_id}"))?;
        args.long(integer(event.sequence)?)?;
        args.display(format_args!("{fingerprint}"))?;
        args.display(format_args!("{}", event.state))?;
        args.display(format_args!("{}", event.state))?;
        match event.phase {
            Some(phase) => args.display(format_args!("{phase}"))?,
            None => args.nullable_text(None)?,
        }
        args.int(i32::from(stored.operation.phase_mask))?;
        args.nullable_text(None)?;
        args.text(&event.reason)?;
        args.text(canonical.as_str())?;
        args.timestamp(event.recorded_at)?;
        args.long(integer(encoded_bytes)?)?;
        args.execute(&transaction, "INSERT INTO control_operation_event(operation_id,sequence,completion_fingerprint,previous_state,state,phase,phase_mask,actor,reason,evidence,recorded_at,encoded_bytes) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)").await?;
        stored.committed(&transaction).await
        }.await;
        commit.conclude(transaction, result).await
    }
}

pub(super) struct Reconcile {
    pub(super) operation_id: OperationId,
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
            return Err(transition_error(&OperationStage::from(&stored.operation), transition.state));
        }
        append(
            &transaction,
            &Journal::from(&stored),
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
