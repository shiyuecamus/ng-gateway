//! Atomic durable admission and append-only control phase/evidence transitions.
//!
//! Capacity is the retained serialized audit payload plus reserved future event payloads,
//! not SQLite file size or process RSS. No network work is performed in these transactions.

use feedback::{Decision, Observers};
mod broker;
pub mod feedback;
mod history;
mod journal;
mod list;
mod mutation;
pub(crate) mod native;
mod receiving;
pub(crate) mod recovery;
mod registration;
mod snapshot;

use crate::{
    control_operation::mutation::{
        GrantDispatch, Reconcile, RecordCompletion, RecordTransition, RequestCancellation,
    },
    writer::{SqliteWriter, WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use journal::Journal;
use native::AuditArguments;
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, SessionProof},
    domain::{
        control::{
            feedback::Dispatch,
            intent::{OriginalIntent, Structure},
            ControlCancellation, ControlCapacity, ControlOperation, ControlOperationEvent,
            ControlReconciliation, ControlTransition, OperationStage,
        },
        control_request::CancelControlRequest,
    },
    error::{
        auth::AuthError,
        storage::{StorageError, WriterError},
        NGError, NGResult,
    },
    json_copy::{self, CopyError, Source},
    ports::control_history::{
        ControlHistoryPage, ControlHistoryReader, ControlHistorySnapshot, ControlOperationSearch,
    },
    web::input::InputRetention,
};
use std::{
    io::{Error as IoError, Result as StdResult, Write},
    mem,
    str::FromStr,
    sync::{Arc, OnceLock},
};

use super::control_authority::{ControlAuthorityRepository, JsonLimits};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    broker::Refusal,
    control::{
        binding::{ControlBinding, ControlBindingError, ControlFootprint, PhysicalAuthorityId},
        phase::ControlSendPhase,
        state::ControlOperationState,
    },
    identity::{BusinessKey, CompletionFingerprint, DeviceId, IntentFingerprint, OperationId},
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use ng_gateway_sdk::control::ControlOutcome;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr, QueryResult,
    Statement, TransactionTrait, Value,
};
use serde::{de::value::Error as ValueError, Deserialize, Serialize};
use serde_json::{Error as JsonError, Value as JsonValue};
use sha2::{Digest, Sha256};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ControlError {
    #[error(transparent)]
    Writer(#[from] WriterError),
    /// Original-domain receiving storage could not admit control data.
    #[error("control data admission refused")]
    ReceivingCapacity,
    #[error(transparent)]
    Authorization(#[from] AuthError),
    #[error("operator cancellation is unsupported or too late for operation {0}")]
    CancellationUnavailable(OperationId),
    #[error(transparent)]
    Database(#[from] DbErr),
    #[error(transparent)]
    Encoding(#[from] JsonError),
    #[error(transparent)]
    Binding(#[from] ControlBindingError),
    #[error("invalid control input: {0}")]
    InvalidInput(String),
    #[error("control operation {0} does not exist")]
    Missing(OperationId),
    #[error("idempotency principal/scope/key has a different authenticated client request")]
    IdempotencyConflict,
    /// A committed refusal fences a new registration under the same business identity.
    #[error("original control intent was refused: {0:?}")]
    PreviouslyRefused(Refusal),
    #[error("control operation {0} already has different driver completion evidence")]
    CompletionEvidenceConflict(OperationId),
    #[error("operation UUID {0} is already assigned to a different identity")]
    OperationIdConflict(OperationId),
    #[error("physical authority {authority_id} footprint {footprint:?} is occupied by unresolved operation {operation_id}")]
    TargetBusy {
        authority_id: PhysicalAuthorityId,
        footprint: ControlFootprint,
        operation_id: OperationId,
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
        operation_id: OperationId,
    },
    #[error("device {0} has no engineering control route binding")]
    RouteBindingMissing(DeviceId),
    #[error("device {0} control route is unverified or its verified configuration changed")]
    RouteBindingUnverified(DeviceId),
    #[error("engineering control revision changed: expected {expected}, actual {actual}")]
    EngineeringConflict { expected: u64, actual: u64 },
    #[error("durable control capacity is exhausted")]
    CapacityExhausted,
    #[error("operation {operation_id} changed: expected {expected_state:?}/{expected_phase:?}, actual {actual_state:?}/{actual_phase:?}")]
    StateConflict {
        operation_id: OperationId,
        expected_state: ControlOperationState,
        expected_phase: Option<ControlSendPhase>,
        actual_state: ControlOperationState,
        actual_phase: Option<ControlSendPhase>,
    },
    #[error(
        "operation {operation_id} cannot transition from {state:?}/{phase:?} to {requested:?}"
    )]
    InvalidTransition {
        operation_id: OperationId,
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
    Created {
        /// Immutable operation returned to the requester.
        operation: BackingOwner<ControlOperation, ByteLease>,
        /// Only the transaction creating the operation can start these observers.
        feedback: Option<Shared<[Decision]>>,
    },
    /// Complete existing row, decoded before identity conflict comparison.
    Existing(BackingOwner<ControlOperation, ByteLease>),
}

/// Retain the exact original and its validated encoding for this operation only.
/// Queue admission, the current journal and the CAS conditions are checked per write.
pub struct CompletionReport {
    writer: Arc<SqliteWriter>,
    admission: WriteAdmission,
    input: Shared<CompletionInput>,
}

struct CompletionInput {
    operation_id: OperationId,
    evidence: BackingOwner<JsonValue, ByteLease>,
    encoding: OnceLock<CompletionEncoding>,
    receiving: Shared<DataLease>,
}

struct CompletionEncoding {
    limits: JsonLimits,
    canonical: BackingOwner<String, ByteLease>,
    fingerprint: CompletionFingerprint,
}

impl CompletionReport {
    /// Retry persistence without re-executing the driver or rebuilding its evidence.
    pub async fn persist(&self) -> Result<OperationStage, ControlError> {
        self.writer
            .submit(self.admission, || Ok(RecordCompletion(self.input.clone())))
            .await
    }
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

/// Durable control reads and mutations bound to this installation's original pool.
pub struct SqliteControlOperations {
    observers: Arc<Observers>,
    db: DatabaseConnection,
    writer: Arc<SqliteWriter>,
}

/// Read retained operation discovery from the installed SQLite pool.
pub struct SqliteControlHistoryReader {
    db: DatabaseConnection,
}

impl SqliteControlHistoryReader {
    /// Bind the initialized pool once at installation.
    pub(super) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Read the operation and ordered events into the caller's original receiving domain.
    pub async fn read_snapshot(
        &self,
        operation_id: OperationId,
        receiving: &Shared<DataLease>,
    ) -> NGResult<Option<(ControlOperation, Vec<ControlOperationEvent>)>> {
        let transaction = self.db.begin().await.map_err(StorageError::database)?;
        let snapshot = SqliteControlOperations::history(&transaction, operation_id, receiving)
            .await
            .map_err(|error| error.into_received_error(receiving))?;
        transaction.commit().await.map_err(StorageError::database)?;
        Ok(snapshot)
    }
}

#[async_trait]
impl ControlHistoryReader for SqliteControlHistoryReader {
    async fn list(
        &self,
        search: ControlOperationSearch<'_>,
        retention: &InputRetention,
    ) -> NGResult<ControlHistoryPage> {
        let receiving = retention.storage_credit();
        SqliteControlOperations::list(&self.db, search, receiving)
            .await
            .map_err(|error| error.into_received_error(receiving))
    }

    async fn find_identity(
        &self,
        principal: &str,
        scope: &str,
        key: &BusinessKey,
        limits: &ControlCapacity,
        retention: &InputRetention,
    ) -> NGResult<Option<OperationId>> {
        let receiving = retention.storage_credit();
        self.retained_identity(principal, scope, key, limits, receiving)
            .await
            .map_err(|error| error.into_received_error(receiving))
    }

    async fn snapshot(
        &self,
        operation_id: OperationId,
        retention: &InputRetention,
    ) -> NGResult<Option<ControlHistorySnapshot>> {
        let receiving = retention.storage_credit();
        let tx = self.db.begin().await.map_err(StorageError::database)?;
        let snapshot = SqliteControlOperations::history(&tx, operation_id, receiving)
            .await
            .map_err(|error| error.into_received_error(receiving))?;
        let result = if let Some((operation, events)) = snapshot {
            let feedback = feedback::evidence(&tx, operation_id, receiving)
                .await
                .map_err(|error| error.into_received_error(receiving))?;
            Some(ControlHistorySnapshot {
                operation,
                events,
                feedback,
            })
        } else {
            None
        };
        tx.commit().await.map_err(StorageError::database)?;
        Ok(result)
    }
}

impl SqliteControlOperations {
    /// Keep accepted physical completions independent of discretionary SQL demand.
    fn write_admission(class: WriteClass, owned_bytes: usize) -> WriteAdmission {
        WriteAdmission {
            class,
            bytes: owned_bytes,
            work: 1,
            deadline: None,
        }
    }

    /// Install the durable operation owner without exposing the underlying connection.
    pub(super) fn new(db: DatabaseConnection, writer: Arc<SqliteWriter>) -> Self {
        Self {
            db,
            writer,
            observers: Arc::default(),
        }
    }

    /// Read the operation's retained protocol outcome from the installed pool.
    pub async fn retained_outcome_state(
        &self,
        id: OperationId,
    ) -> Result<ControlOperationState, ControlError> {
        Self::retained_outcome_on(&self.db, id).await
    }

    /// Read authenticated idempotency before resolving a possibly changed/deleted target.
    /// Registration repeats this check inside its writer transaction to close the race.
    pub async fn get_by_idempotency(
        &self,
        principal: &str,
        scope: &str,
        key: &BusinessKey,
        client_request: &OriginalIntent,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<BackingOwner<ControlOperation, ByteLease>>, ControlError> {
        let db = &self.db;
        let fingerprint =
            FingerprintWriter::intent(principal, scope, key, client_request, limits, receiving)?;
        match Self::find_by_identity(db, principal, scope, key, limits, receiving).await? {
            Some(operation) if operation.fingerprint != fingerprint => {
                Err(ControlError::IdempotencyConflict)
            }
            Some(operation) => Ok(Some(operation)),
            None => Ok(None),
        }
    }

    /// Grant exactly one possible send, committed before the caller performs I/O.
    pub async fn record_dispatch(
        &self,
        operation_id: OperationId,
        expected_state: ControlOperationState,
        expected_phase: Option<ControlSendPhase>,
        phase: ControlSendPhase,
        dispatch: Dispatch,
        receiving: &Shared<DataLease>,
    ) -> Result<OperationStage, ControlError> {
        let mut admission =
            Self::write_admission(WriteClass::Control, mem::size_of::<GrantDispatch>());
        for baseline in &dispatch.baselines {
            admission.charge_bytes(baseline.original.get().len() + mem::size_of_val(baseline))?;
            admission.work += 1;
        }
        self.writer
            .submit(admission, || {
                Ok(GrantDispatch {
                    operation_id,
                    expected_state,
                    expected_phase,
                    phase,
                    dispatch,
                    receiving: receiving.clone(),
                })
            })
            .await
    }

    /// Serialize cancellation with grants in the same writer, without resolving another route.
    pub async fn request_cancellation(
        &self,
        operation_id: OperationId,
        request: &CancelControlRequest,
        principal: &AuthenticatedPrincipal,
        policy_revision: i64,
        receiving: &Shared<DataLease>,
    ) -> Result<ControlOperation, ControlError> {
        request
            .validate()
            .map_err(|error| invalid(&error.to_string()))?;
        let proof = SessionProof::try_from(principal)?;
        let admission = Self::write_admission(
            WriteClass::Control,
            request
                .reason
                .len()
                .saturating_add(request.idempotency_key.backing()),
        );
        self.writer
            .submit(admission, || {
                let copied = request
                    .reason
                    .len()
                    .saturating_add(request.idempotency_key.backing());
                let input = self.writer.retain_input(copied)?;
                Ok(RequestCancellation {
                    operation_id,
                    request: BackingOwner::new(request.clone(), input),
                    proof,
                    user_id: principal.user_id,
                    policy_revision,
                    receiving: receiving.clone(),
                })
            })
            .await
    }

    /// Persist protocol evidence; this cannot grant a send or erase an unknown result.
    pub async fn record_transition(
        &self,
        operation_id: OperationId,
        expected_state: ControlOperationState,
        expected_phase: Option<ControlSendPhase>,
        transition: ControlTransition,
        receiving: &Shared<DataLease>,
    ) -> Result<OperationStage, ControlError> {
        if matches!(
            transition.state,
            ControlOperationState::ReleasePending | ControlOperationState::ReleasePendingLate
        ) {
            return Err(invalid(
                "a retained selection requires a typed Operate outcome",
            ));
        }
        let mut admission =
            Self::write_admission(WriteClass::Completion, transition.reason.capacity());
        if let Some(evidence) = &transition.evidence {
            admission.charge_json(evidence, self.writer.application_work_limit())?;
        }
        self.writer
            .submit(admission, || {
                Ok(RecordTransition {
                    retained: None,
                    operation_id,
                    expected_state,
                    expected_phase,
                    transition,
                    receiving: receiving.clone(),
                })
            })
            .await
    }

    /// Preserve the original correlated result without releasing the selected object.
    /// The writer checks the actual phase, source state and completion profile again.
    pub async fn retain_operate(
        &self,
        operation_id: OperationId,
        expected_state: ControlOperationState,
        outcome: ControlOutcome,
        reason: &str,
        receiving: &Shared<DataLease>,
    ) -> Result<OperationStage, ControlError> {
        let retained = OperateReport {
            operate_outcome: outcome,
        };
        let terminal = retained.terminal()?;
        let state = if expected_state == ControlOperationState::Indeterminate {
            ControlOperationState::ReleasePendingLate
        } else {
            ControlOperationState::ReleasePending
        };
        let evidence = json_copy::field(
            receiving,
            "operateOutcome",
            Source::Outcome(&retained.operate_outcome),
        )?;
        let mut admission = Self::write_admission(WriteClass::Completion, reason.len());
        admission.charge_json(&evidence, self.writer.application_work_limit())?;
        let reason = receiving
            .format(format_args!("{reason}"))
            .map_err(|_| ControlError::ReceivingCapacity)?;
        self.writer
            .submit(admission, || {
                let evidence = evidence
                    .transfer(receiving)
                    .map_err(|_| ControlError::ReceivingCapacity)?;
                Ok(RecordTransition {
                    operation_id,
                    expected_state,
                    expected_phase: Some(ControlSendPhase::Operate),
                    retained: Some(terminal),
                    transition: ControlTransition {
                        state,
                        reason,
                        evidence: Some(evidence),
                    },
                    receiving: receiving.clone(),
                })
            })
            .await
    }

    /// Measure one immutable driver report before the first attempt. Only the
    /// installed writer may seal it against the operation's durable limits.
    pub fn prepare_completion(
        &self,
        operation_id: OperationId,
        evidence: BackingOwner<JsonValue, ByteLease>,
        receiving: &Shared<DataLease>,
    ) -> Result<CompletionReport, ControlError> {
        if !evidence.retained().is_admitted_by(receiving.budget()) {
            return Err(ControlError::ReceivingCapacity);
        }
        let mut admission =
            Self::write_admission(WriteClass::Completion, mem::size_of::<CompletionInput>());
        admission.charge_json(&evidence, self.writer.application_work_limit())?;
        let input = Shared::try_new(receiving.budget(), || CompletionInput {
            operation_id,
            evidence,
            encoding: OnceLock::new(),
            receiving: receiving.clone(),
        })
        .map_err(|_| ControlError::ReceivingCapacity)?;
        Ok(CompletionReport {
            writer: Arc::clone(&self.writer),
            admission,
            input,
        })
    }

    /// Verify late protocol evidence or record an operator's independent resolution.
    pub async fn reconcile_unresolved(
        &self,
        operation_id: OperationId,
        resolution: ControlReconciliation,
        receiving: &Shared<DataLease>,
    ) -> Result<ControlOperation, ControlError> {
        let mut admission = Self::write_admission(
            WriteClass::Completion,
            mem::size_of::<ControlReconciliation>(),
        );
        let (reason, evidence) = match &resolution {
            ControlReconciliation::VerifiedSelectionResponse { reason, evidence }
            | ControlReconciliation::VerifiedCompletion {
                reason, evidence, ..
            }
            | ControlReconciliation::VerifiedCancelResponse { reason, evidence }
            | ControlReconciliation::VerifiedReleaseResponse {
                reason, evidence, ..
            } => (reason, evidence),
            ControlReconciliation::Operator {
                principal,
                reason,
                evidence,
                ..
            } => {
                admission.charge_bytes(principal.capacity())?;
                (reason, evidence)
            }
        };
        admission.charge_bytes(reason.capacity())?;
        admission.charge_json(evidence, self.writer.application_work_limit())?;
        self.writer
            .submit(admission, || {
                Ok(Reconcile {
                    operation_id,
                    resolution,
                    receiving: receiving.clone(),
                })
            })
            .await
    }

    async fn retained_outcome_on<C: ConnectionTrait>(
        db: &C,
        operation_id: OperationId,
    ) -> Result<ControlOperationState, ControlError> {
        let row = db
            .query_one_raw(statement(
                "SELECT evidence FROM control_operation_event WHERE operation_id=? AND state IN ('releasePending','releasePendingLate') AND previous_state IS NOT state AND completion_fingerprint IS NULL ORDER BY sequence DESC LIMIT 1",
                vec![operation_id.to_string().into()],
            ))
            .await?
            .ok_or_else(|| invalid("control selection has no retained Operate result"))?;
        let report: OperateReport = serde_json::from_str(&row.try_get::<String>("", "evidence")?)?;
        report.terminal()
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
    id: OperationId,
) -> Result<Option<StoredOperation>, ControlError> {
    db.query_one_raw(statement(
        "SELECT * FROM control_operation WHERE operation_id=?",
        vec![id.to_string().into()],
    ))
    .await?
    .map(operation_from_row)
    .transpose()
}

async fn required<C: ConnectionTrait>(
    db: &C,
    id: OperationId,
) -> Result<StoredOperation, ControlError> {
    load(db, id).await?.ok_or(ControlError::Missing(id))
}

fn compare_stage(
    operation: &OperationStage,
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

fn transition_error(operation: &OperationStage, requested: ControlOperationState) -> ControlError {
    ControlError::InvalidTransition {
        operation_id: operation.operation_id,
        state: operation.state,
        phase: operation.phase,
        requested,
    }
}

async fn append(
    db: &DatabaseTransaction,
    stored: &Journal,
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
    let reason = receiving
        .budget()
        .format(format_args!("{reason}"))
        .map_err(|_| ControlError::ReceivingCapacity)?;
    reason.consume(|reason| async {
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
        evidence: transition.evidence,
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
}

fn operation_from_row(row: QueryResult) -> Result<StoredOperation, ControlError> {
    let operation = ControlOperation {
        operation_id: uuid(&row.try_get::<String>("", "operation_id")?)?,
        principal: row.try_get("", "principal")?,
        scope: row.try_get("", "scope")?,
        idempotency_key: row
            .try_get::<String>("", "idempotency_key")?
            .parse()
            .map_err(|_| invalid("invalid control business key"))?,
        client_request: serde_json::from_str(&row.try_get::<String>("", "client_request")?)?,
        fingerprint: row
            .try_get::<String>("", "fingerprint")?
            .parse()
            .map_err(|_| invalid("invalid intent fingerprint"))?,
        completion_fingerprint: row
            .try_get::<Option<String>>("", "completion_fingerprint")?
            .map(|s| s.parse())
            .transpose()
            .map_err(|_| invalid("invalid completion fingerprint"))?,
        cancellation: row
            .try_get::<Option<String>>("", "cancellation_json")?
            .map(|value| serde_json::from_str(&value))
            .transpose()?,
        target_snapshot: serde_json::from_str(&row.try_get::<String>("", "target_snapshot")?)?,
        channel_id: row
            .try_get::<i32>("", "channel_id")?
            .try_into()
            .map_err(|_| invalid("invalid stored channel_id"))?,
        device_id: row
            .try_get::<i32>("", "device_id")?
            .try_into()
            .map_err(|_| invalid("invalid stored device_id"))?,
        authority_binding_revision: row
            .try_get::<i64>("", "authority_binding_revision")?
            .try_into()
            .map_err(|_| invalid("invalid stored authority_binding_revision"))?,
        binding: serde_json::from_str::<ControlBinding>(
            &row.try_get::<String>("", "binding_json")?,
        )?
        .normalize(
            usize::try_from(positive(row.try_get("", "max_footprints")?)?)
                .map_err(|_| invalid("invalid stored footprint limit"))?,
            usize::try_from(positive(row.try_get("", "max_binding_bytes")?)?)
                .map_err(|_| invalid("invalid stored binding limit"))?,
        )?,
        configuration_revision: row
            .try_get::<i64>("", "configuration_revision")?
            .try_into()
            .map_err(|_| invalid("invalid stored configuration_revision"))?,
        deadline: row.try_get("", "deadline")?,
        state: row
            .try_get::<String>("", "state")?
            .parse()
            .map_err(|error: ValueError| DbErr::Type(error.to_string()))?,
        phase: row
            .try_get::<Option<String>>("", "phase")?
            .map(|value| value.parse())
            .transpose()
            .map_err(|error: ValueError| DbErr::Type(error.to_string()))?,
        phase_mask: u8::try_from(row.try_get::<i32>("", "phase_mask")?)
            .map_err(|_| invalid("invalid stored phase mask"))?,
        event_count: nonnegative(row.try_get("", "event_count")?)?,
        created_at: row.try_get("", "created_at")?,
        updated_at: row.try_get("", "updated_at")?,
    };
    validate_resolution(&operation)?;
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

fn validate_resolution(operation: &ControlOperation) -> Result<(), ControlError> {
    let target = &operation.target_snapshot;
    target
        .resolution
        .validate(
            operation.channel_id,
            operation.device_id,
            &operation.binding,
        )
        .map_err(|_| invalid("resolved target differs from durable coordinates"))?;
    match target.user_authorization {
        Some(proof)
            if proof.user_id > 0
                && !proof.session_id.is_nil()
                && operation
                    .principal
                    .strip_prefix("user:")
                    .and_then(|id| id.parse::<i32>().ok())
                    == Some(proof.user_id) =>
        {
            Ok(())
        }
        None if operation.principal.starts_with("app:") => Ok(()),
        _ => Err(invalid(
            "control principal differs from the authorization witness",
        )),
    }
}

/// The only durable event that may supply an Operate result after selection release.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct OperateReport {
    operate_outcome: ControlOutcome,
}

impl OperateReport {
    fn terminal(&self) -> Result<ControlOperationState, ControlError> {
        match &self.operate_outcome {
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
}

pub(crate) fn statement(sql: &str, values: Vec<Value>) -> Statement {
    Statement::from_sql_and_values(DatabaseBackend::Sqlite, sql, values)
}
pub(crate) fn invalid(reason: &str) -> ControlError {
    ControlError::InvalidInput(reason.into())
}
pub(crate) fn uuid(value: &str) -> Result<OperationId, ControlError> {
    OperationId::from_str(value).map_err(|_| invalid("invalid stored operation UUID"))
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

/// SQL and replay borrow the same document. Only the inline digest survives a read.
struct FingerprintWriter(Sha256);

impl Write for FingerprintWriter {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

impl FingerprintWriter {
    /// Shared original identity calculation for replay and registration.
    fn intent(
        principal: &str,
        scope: &str,
        key: &BusinessKey,
        client_request: &OriginalIntent,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> Result<IntentFingerprint, ControlError> {
        history::received_identity_validation(principal, scope, key.as_ref(), limits, receiving)?;
        if !client_request.text().starts_with('{') {
            return Err(ControlError::InvalidInput(
                receiving
                    .format(format_args!("canonical client request must be an object"))
                    .map_err(|_| ControlError::ReceivingCapacity)?,
            ));
        }
        let mut structure = Structure::default();
        let original = client_request.text();
        if !structure.observe(
            original.as_bytes(),
            limits.max_json_depth,
            limits.max_json_nodes,
        ) || !structure.complete()
        {
            return Err(invalid("control JSON exceeds depth or node-work budget"));
        }
        if original.len() as u64 > limits.max_request_bytes {
            return Err(invalid(
                "control encoded payload rejected: control encoded payload limit exceeded",
            ));
        }
        // Fields are in canonical key order. Feed the original validated payload directly
        // into the digest and use the JSON adapter exactly once for each escaped identifier.
        let mut digest = FingerprintWriter(Sha256::new());
        digest.0.update(br#"{"clientRequest":"#);
        digest.0.update(original.as_bytes());
        digest.0.update(br#","idempotencyKey":"#);
        serde_json::to_writer(&mut digest, key)?;
        digest.0.update(br#","principal":"#);
        serde_json::to_writer(&mut digest, principal)?;
        digest.0.update(br#","scope":"#);
        serde_json::to_writer(&mut digest, scope)?;
        digest.0.update(b"}");
        Ok(IntentFingerprint::from(<[u8; 32]>::from(
            digest.0.finalize(),
        )))
    }
}

pub(crate) fn canonical_json(
    value: &JsonValue,
    maximum: u64,
    max_depth: usize,
    max_nodes: usize,
) -> Result<String, ControlError> {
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
                // serde_json is pinned to sorted maps. A feature change must not silently
                // change a durable identity or introduce an extra materialized graph.
                if !values.keys().is_sorted() {
                    return Err(invalid("noncanonical control object key order"));
                }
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
    let size = encoded_size(value, maximum)?;
    let mut output = Vec::new();
    output
        .try_reserve_exact(usize::try_from(size).map_err(|_| ControlError::ReceivingCapacity)?)
        .map_err(|_| ControlError::ReceivingCapacity)?;
    serde_json::to_writer(&mut output, value)?;
    String::from_utf8(output).map_err(|_| invalid("invalid control JSON encoding"))
}

struct Counter {
    used: u64,
    maximum: u64,
}
impl Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.used = self
            .used
            .checked_add(bytes.len() as u64)
            .filter(|used| *used <= self.maximum)
            .ok_or_else(|| IoError::other("control encoded payload limit exceeded"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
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
impl From<ControlError> for NGError {
    fn from(error: ControlError) -> Self {
        if matches!(error, ControlError::ReceivingCapacity) {
            return Self::DataAdmission;
        }
        if let ControlError::PreviouslyRefused(reason) = error {
            return Self::BrokerRefused(reason);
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
#[path = "../../tests/unit/control_operation/json_copy.rs"]
mod json_copy_tests;
