//! Protocol control dispatch phases shared by driver progress and durable host audit.

use crate::{
    admission::DataLease,
    allocation::Shared,
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
    southward::{RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint},
};
use tokio::time::{self, Instant as TimeInstant};

use ng_gateway_models::{
    control::{binding::ControlBinding, method::MethodInput, phase::ControlSendPhase},
    identity::{
        BindingRevision, BusinessKey, ChannelId, ConfigurationRevision, DeviceId, OperationId,
    },
    value::NGValue,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

/// Pure resolution input: the same validated models and values that will be executed.
pub enum ControlBindingRequest<'a> {
    /// A method may have no inputs. The object and effect scope live on the action.
    Method {
        device: &'a dyn RuntimeDevice,
        action: &'a dyn RuntimeAction,
        arguments: &'a [MethodInput],
    },
    Point {
        device: &'a dyn RuntimeDevice,
        point: &'a dyn RuntimePoint,
        value: &'a NGValue,
    },
    Action {
        device: &'a dyn RuntimeDevice,
        action: &'a dyn RuntimeAction,
        parameters: &'a [(Arc<dyn RuntimeParameter>, NGValue)],
    },
}

/// Host-authenticated identity, retained unchanged across transport and queue boundaries.
#[derive(Debug, Clone)]
pub struct ControlIdentity {
    pub operation_id: OperationId,
    pub principal: Arc<str>,
    pub scope: Arc<str>,
    pub idempotency_key: BusinessKey,
}

/// The exact resolved runtime object authorized by the host.
#[derive(Debug, Clone)]
pub struct ControlTarget {
    /// Installed channel, distinct from the addressed device.
    pub channel_id: ChannelId,
    /// Device selected by the authenticated request.
    pub device_id: DeviceId,
    /// Complete globally locked physical scope, independent of the channel's routing identity.
    pub binding: ControlBinding,
    /// Verified engineering route revision used when resolving this operation.
    pub authority_binding_revision: BindingRevision,
    /// Installed channel configuration at the point of resolution.
    pub configuration_revision: ConfigurationRevision,
    pub generation: IngressGeneration,
}

/// Maximum escaped UTF-8 bytes of an auxiliary control diagnostic, excluding the JSON quotes.
/// Address, status code, acceptance and partial execution are always separate evidence.
pub const DIAGNOSTIC_BYTES: usize = 160;

/// Preserve a bounded human-readable prefix without cutting a Unicode scalar.
/// Compute an upper bound for the native compact JSON serializer including escapes.
pub fn control_diagnostic(mut reason: String) -> String {
    let mut remaining = DIAGNOSTIC_BYTES;
    for (index, character) in reason.char_indices() {
        let bytes = match character {
            '"' | '\\' => 2,
            '\u{0000}'..='\u{001f}' => 6,
            _ => character.len_utf8(),
        };
        let Some(next) = remaining.checked_sub(bytes) else {
            reason.truncate(index);
            reason.shrink_to_fit();
            break;
        };
        remaining = next;
    }
    reason
}

/// Protocol evidence is distinct from a field observation of the requested value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolCompletion {
    /// Every item completed positively under its required protocol contract.
    Succeeded,
    /// No item succeeded and at least one has a correlated negative response.
    Rejected,
    /// Some items succeeded; all others were definitively rejected or never sent.
    Partial,
}

impl From<bool> for ProtocolCompletion {
    fn from(succeeded: bool) -> Self {
        if succeeded {
            Self::Succeeded
        } else {
            Self::Rejected
        }
    }
}

/// Protocol evidence is distinct from a field observation of the requested value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ControlOutcome {
    /// The remote service accepted the request; field execution is not inferred.
    ServiceAccepted { response: Option<Value> },
    /// A correlated protocol termination positively completed the operation.
    ProtocolSucceeded {
        evidence: Value,
        response: Option<Value>,
    },
    /// A correlated negative service/termination response rejected the operation.
    ProtocolRejected { evidence: Value },
    /// A previously selected control was released by a correlated Cancel response.
    /// This does not mean its intended Operate was accepted or executed.
    SelectionCancelled { evidence: Value },
    /// Every item has a definite result: at least one accepted and one known nonaccepted.
    /// Unsent items require native ownership evidence and remain distinct from remote rejection.
    PartialServiceAcceptance { evidence: Value },
    /// All effects are known, with positive completions and rejected/unsent items.
    /// This never asserts atomic application of the batch.
    PartialProtocolCompletion { evidence: Value },
    /// The native owner proved that no command reached its writer boundary.
    NotSent { reason: String, evidence: Value },
    /// Some effects remain uncertain; retain any already verified partial evidence.
    Indeterminate {
        reason: String,
        evidence: Option<Value>,
    },
    /// Transport submission has no correlated remote service confirmation.
    SentWithoutConfirmation { reason: String },
}

/// The host owns persistence; drivers cannot grant themselves permission to send.
#[async_trait::async_trait]
pub trait ControlProgress: Send + Sync + 'static {
    /// Validate a worst-case final driver-completion envelope against the retained audit budget.
    /// This read-only admission check grants no network operation.
    async fn validate_completion_evidence(&self, evidence: Value) -> DriverResult<()>;
    /// Commit a unique dispatch phase before the caller performs the side effect.
    async fn record_dispatch(&self, phase: ControlSendPhase) -> DriverResult<()>;
    /// Persist a verified selection response while retaining target occupancy.
    /// A late response preserves Indeterminate and cannot grant another send.
    async fn record_selected(&self, evidence: Value) -> DriverResult<()>;
    /// Enhanced security acceptance retains occupancy until termination or reconciliation.
    async fn record_awaiting_termination(&self, evidence: Value) -> DriverResult<()>;
    /// Preserve verified late termination even after the request deadline has passed.
    async fn record_termination(
        &self,
        completion: ProtocolCompletion,
        evidence: Value,
    ) -> DriverResult<()>;
    /// Persist an Operate result while the peer still holds an operate-many selection.
    /// This retains physical occupancy until a separately granted Cancel is confirmed.
    async fn record_release_pending(&self, outcome: ControlOutcome) -> DriverResult<()>;
    /// Confirm the Cancel that releases an operate-many selection after its Operate result.
    async fn record_selection_released(&self, evidence: Value) -> DriverResult<()>;
    /// Confirm Cancel of a selected control that never sent Operate.
    async fn record_selection_cancelled(&self, evidence: Value) -> DriverResult<()>;
}

/// One absolute host deadline and one durable progress owner for the whole operation.
#[derive(Clone)]
pub struct ControlContext<Receiving = Shared<DataLease>> {
    identity: ControlIdentity,
    target: ControlTarget,
    deadline: Instant,
    cancel: CancellationToken,
    progress: Arc<dyn ControlProgress>,
    /// The exact host data receipt follows protocol work and its derived data.
    receiving: Receiving,
}

impl<Receiving> ControlContext<Receiving> {
    /// Bound the largest response or evidence shape as well as an indeterminate
    /// diagnostic. The larger kind tag and full diagnostic dominate all batch branches.
    pub async fn preflight_batch(&self, evidence: Value) -> DriverResult<()> {
        self.validate_completion_evidence(serde_json::json!({
            "driverCompletion": {
                "kind":"partialProtocolCompletion",
                "reason":"x".repeat(DIAGNOSTIC_BYTES),
                "evidence":evidence,
            }
        }))
        .await
    }

    /// Evidence that cannot fit the registered audit must be rejected before a phase grant.
    pub async fn validate_completion_evidence(&self, evidence: Value) -> DriverResult<()> {
        self.remaining()?;
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(DriverError::InvalidStateError("control audit preflight cancelled".into())),
            _ = time::sleep_until(self.deadline.into()) => Err(DriverError::Timeout(Duration::ZERO)),
            result = self.progress.validate_completion_evidence(evidence) => result,
        }
    }
    pub fn identity(&self) -> &ControlIdentity {
        &self.identity
    }
    pub fn target(&self) -> &ControlTarget {
        &self.target
    }
    pub fn deadline(&self) -> Instant {
        self.deadline
    }
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Borrow the original host data capability before creating derived protocol data.
    pub fn receiving(&self) -> &Receiving {
        &self.receiving
    }

    pub fn new(
        identity: ControlIdentity,
        target: ControlTarget,
        deadline: Instant,
        cancel: CancellationToken,
        progress: Arc<dyn ControlProgress>,
        receiving: Receiving,
    ) -> Self {
        Self {
            identity,
            target,
            deadline,
            cancel,
            progress,
            receiving,
        }
    }

    /// Move the receiving backing while preserving the same authority, progress and deadline.
    pub fn try_map_receiving<Output, Error>(
        self,
        map: impl FnOnce(Receiving) -> Result<Output, Error>,
    ) -> Result<ControlContext<Output>, Error> {
        Ok(ControlContext::new(
            self.identity,
            self.target,
            self.deadline,
            self.cancel,
            self.progress,
            map(self.receiving)?,
        ))
    }

    /// Compute remaining time without allocating a fresh per-layer timeout budget.
    pub fn remaining(&self) -> DriverResult<Duration> {
        if self.cancel.is_cancelled() {
            return Err(DriverError::InvalidStateError(
                "control operation cancelled".into(),
            ));
        }
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or(DriverError::Timeout(Duration::ZERO))
    }

    /// A grant that finishes after expiry never permits a subsequent network send.
    pub async fn before_send(&self, phase: ControlSendPhase) -> DriverResult<()> {
        self.remaining()?;
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(DriverError::InvalidStateError("control operation cancelled before send".into())),
            result = time::timeout_at(TimeInstant::from_std(self.deadline), self.progress.record_dispatch(phase)) => {
                result.map_err(|_| DriverError::Timeout(Duration::ZERO))??;
            }
        }
        self.remaining()?;
        Ok(())
    }

    /// Selection evidence does not itself authorize Operate.
    pub async fn selected(&self, evidence: Value) -> DriverResult<()> {
        self.progress.record_selected(evidence).await
    }

    /// Service acceptance retains occupancy when protocol termination is required.
    pub async fn awaiting_termination(&self, evidence: Value) -> DriverResult<()> {
        self.progress.record_awaiting_termination(evidence).await
    }

    /// The protocol owner must verify association, object, control number and origin first.
    pub async fn terminated(
        &self,
        completion: ProtocolCompletion,
        evidence: Value,
    ) -> DriverResult<()> {
        self.progress.record_termination(completion, evidence).await
    }

    pub async fn release_pending(&self, outcome: ControlOutcome) -> DriverResult<()> {
        self.progress.record_release_pending(outcome).await
    }

    pub async fn selection_released(&self, evidence: Value) -> DriverResult<()> {
        self.progress.record_selection_released(evidence).await
    }

    pub async fn selection_cancelled(&self, evidence: Value) -> DriverResult<()> {
        self.progress.record_selection_cancelled(evidence).await
    }
}
