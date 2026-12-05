//! Read the installing host's actual durable authority through its C callbacks.

use super::{
    abi::{
        NgHostControlProgress, NgOperationHandle, NgOperationKey, NgOperationRequest,
        NG_CONTROL_DISPATCH_ACTION, NG_CONTROL_DISPATCH_CANCEL, NG_CONTROL_DISPATCH_OPERATE,
        NG_CONTROL_DISPATCH_PARAMETER_WRITE, NG_CONTROL_DISPATCH_SELECT,
        NG_CONTROL_DISPATCH_SELECT_WITH_VALUE, NG_CONTROL_PROGRESS_AWAITING_TERMINATION,
        NG_CONTROL_PROGRESS_PREFLIGHT, NG_CONTROL_PROGRESS_RELEASE_PENDING,
        NG_CONTROL_PROGRESS_SELECTED, NG_CONTROL_PROGRESS_SELECTION_CANCELLED,
        NG_CONTROL_PROGRESS_SELECTION_RELEASED, NG_CONTROL_TERMINATION_PARTIAL,
        NG_CONTROL_TERMINATION_REJECTED, NG_CONTROL_TERMINATION_SUCCEEDED, NG_STATUS_CANCELLED,
        NG_STATUS_CONFIGURATION, NG_STATUS_CONTROL_AUTHORITY_REVOKED, NG_STATUS_CONTROL_STATE,
        NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_RESOURCE_LIMIT,
        NG_STATUS_RESOURCE_RETIRED,
    },
    client::{Call, Controls, Expectation},
    operation::Retained,
    wire,
};
use crate::{
    admission::ByteBudget,
    control::{ControlOutcome, ControlProgress, ProtocolCompletion},
    error::{DriverError, DriverResult},
};

use bytes::Bytes;
use ng_gateway_models::control::phase::ControlSendPhase;
use serde::Serialize;
use serde_json::Value;
use std::{
    ffi::c_void,
    io::ErrorKind as StdErrorKind,
    num::{NonZeroU64, NonZeroUsize},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

/// Stable progress events for the same original operation's host callbacks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProgressEvent {
    Preflight,
    Dispatch(ControlSendPhase),
    Selected,
    AwaitingTermination,
    Termination(ProtocolCompletion),
    ReleasePending,
    SelectionReleased,
    SelectionCancelled,
}

impl ProgressEvent {
    /// Durable late evidence must continue to its original host after a caller leaves.
    pub fn may_cancel_waiter(self) -> bool {
        matches!(self, Self::Preflight | Self::Dispatch(_))
    }
}

impl From<ProgressEvent> for u32 {
    fn from(event: ProgressEvent) -> Self {
        match event {
            ProgressEvent::Preflight => NG_CONTROL_PROGRESS_PREFLIGHT,
            ProgressEvent::Dispatch(ControlSendPhase::ParameterWrite) => {
                NG_CONTROL_DISPATCH_PARAMETER_WRITE
            }
            ProgressEvent::Dispatch(ControlSendPhase::Action) => NG_CONTROL_DISPATCH_ACTION,
            ProgressEvent::Dispatch(ControlSendPhase::Select) => NG_CONTROL_DISPATCH_SELECT,
            ProgressEvent::Dispatch(ControlSendPhase::SelectWithValue) => {
                NG_CONTROL_DISPATCH_SELECT_WITH_VALUE
            }
            ProgressEvent::Dispatch(ControlSendPhase::Operate) => NG_CONTROL_DISPATCH_OPERATE,
            ProgressEvent::Dispatch(ControlSendPhase::Cancel) => NG_CONTROL_DISPATCH_CANCEL,
            ProgressEvent::Selected => NG_CONTROL_PROGRESS_SELECTED,
            ProgressEvent::AwaitingTermination => NG_CONTROL_PROGRESS_AWAITING_TERMINATION,
            ProgressEvent::Termination(ProtocolCompletion::Succeeded) => {
                NG_CONTROL_TERMINATION_SUCCEEDED
            }
            ProgressEvent::Termination(ProtocolCompletion::Rejected) => {
                NG_CONTROL_TERMINATION_REJECTED
            }
            ProgressEvent::Termination(ProtocolCompletion::Partial) => {
                NG_CONTROL_TERMINATION_PARTIAL
            }
            ProgressEvent::ReleasePending => NG_CONTROL_PROGRESS_RELEASE_PENDING,
            ProgressEvent::SelectionReleased => NG_CONTROL_PROGRESS_SELECTION_RELEASED,
            ProgressEvent::SelectionCancelled => NG_CONTROL_PROGRESS_SELECTION_CANCELLED,
        }
    }
}

impl TryFrom<u32> for ProgressEvent {
    type Error = u32;

    fn try_from(code: u32) -> Result<Self, u32> {
        match code {
            NG_CONTROL_PROGRESS_PREFLIGHT => Ok(Self::Preflight),
            NG_CONTROL_DISPATCH_PARAMETER_WRITE => {
                Ok(Self::Dispatch(ControlSendPhase::ParameterWrite))
            }
            NG_CONTROL_DISPATCH_ACTION => Ok(Self::Dispatch(ControlSendPhase::Action)),
            NG_CONTROL_DISPATCH_SELECT => Ok(Self::Dispatch(ControlSendPhase::Select)),
            NG_CONTROL_DISPATCH_SELECT_WITH_VALUE => {
                Ok(Self::Dispatch(ControlSendPhase::SelectWithValue))
            }
            NG_CONTROL_DISPATCH_OPERATE => Ok(Self::Dispatch(ControlSendPhase::Operate)),
            NG_CONTROL_DISPATCH_CANCEL => Ok(Self::Dispatch(ControlSendPhase::Cancel)),
            NG_CONTROL_PROGRESS_SELECTED => Ok(Self::Selected),
            NG_CONTROL_PROGRESS_AWAITING_TERMINATION => Ok(Self::AwaitingTermination),
            NG_CONTROL_TERMINATION_SUCCEEDED => {
                Ok(Self::Termination(ProtocolCompletion::Succeeded))
            }
            NG_CONTROL_TERMINATION_REJECTED => Ok(Self::Termination(ProtocolCompletion::Rejected)),
            NG_CONTROL_TERMINATION_PARTIAL => Ok(Self::Termination(ProtocolCompletion::Partial)),
            NG_CONTROL_PROGRESS_RELEASE_PENDING => Ok(Self::ReleasePending),
            NG_CONTROL_PROGRESS_SELECTION_RELEASED => Ok(Self::SelectionReleased),
            NG_CONTROL_PROGRESS_SELECTION_CANCELLED => Ok(Self::SelectionCancelled),
            _ => Err(NG_STATUS_INVALID_BUFFER),
        }
    }
}

type Start = unsafe extern "C" fn(*mut c_void, NgOperationRequest, *mut NgOperationHandle) -> u32;

/// Retain the exact host-issued authority for one running native control.
pub struct NativeControlProgress {
    owner: Retained,
    start: Start,
    controls: Controls,
    generation: NonZeroU64,
    max_evidence: NonZeroUsize,
    original: ByteBudget,
    next: AtomicU64,
}

impl NativeControlProgress {
    /// Retain the host scope and its actual receiving budget.
    ///
    /// # Safety
    /// The original host keeps the supplied complete callback table published through retain.
    pub unsafe fn from_abi(raw: NgHostControlProgress, original: &ByteBudget) -> Result<Self, u32> {
        let (Some(start), Some(cancel), Some(release), Some(generation), Some(max_evidence)) = (
            raw.start,
            raw.cancel,
            raw.release,
            NonZeroU64::new(raw.generation),
            usize::try_from(raw.max_evidence_bytes)
                .ok()
                .and_then(NonZeroUsize::new),
        ) else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        // SAFETY: The installing host holds this exact scope published.
        let owner = unsafe { Retained::open(raw.owner) }?;
        Ok(Self {
            owner,
            start,
            controls: Controls { cancel, release },
            generation,
            max_evidence,
            original: original.clone(),
            next: AtomicU64::new(1),
        })
    }

    async fn submit(&self, event: ProgressEvent, input: Bytes) -> DriverResult<()> {
        let id = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| DriverError::DataAdmission)?;
        let key = NgOperationKey {
            id,
            generation: self.generation.get(),
        };
        let operation = Call::dispatch(
            &self.original,
            key,
            event.into(),
            input,
            self.controls,
            Expectation::Payload,
            |request, output| {
                // SAFETY: This retains the original scoped authority through the dispatch.
                unsafe { (self.start)(self.owner.context(), request, output) }
            },
        )
        .map_err(progress_error)?;
        match operation.payload().await.map_err(progress_error)? {
            None => Ok(()),
            Some(_) => Err(DriverError::InvalidStateError(
                "Unexpected host control progress reply".into(),
            )),
        }
    }

    async fn evidence(&self, event: ProgressEvent, evidence: impl Serialize) -> DriverResult<()> {
        let input = wire::bounded_json(
            &self.original,
            self.max_evidence.get().min(self.original.limit()),
            &evidence,
        )
        .map_err(|error| match error.kind() {
            StdErrorKind::OutOfMemory => DriverError::DataAdmission,
            StdErrorKind::InvalidData => DriverError::ValidationError(
                "Control evidence exceeds its original byte bound".into(),
            ),
            _ => DriverError::ExecutionError(error.to_string()),
        })?;
        drop(evidence);
        self.submit(event, input).await
    }
}

#[async_trait::async_trait]
impl ControlProgress for NativeControlProgress {
    async fn validate_completion_evidence(&self, evidence: Value) -> DriverResult<()> {
        self.evidence(ProgressEvent::Preflight, evidence).await
    }

    async fn record_dispatch(&self, phase: ControlSendPhase) -> DriverResult<()> {
        self.submit(ProgressEvent::Dispatch(phase), Bytes::new())
            .await
    }

    async fn record_selected(&self, evidence: Value) -> DriverResult<()> {
        self.evidence(ProgressEvent::Selected, evidence).await
    }

    async fn record_awaiting_termination(&self, evidence: Value) -> DriverResult<()> {
        self.evidence(ProgressEvent::AwaitingTermination, evidence)
            .await
    }

    async fn record_termination(
        &self,
        completion: ProtocolCompletion,
        evidence: Value,
    ) -> DriverResult<()> {
        self.evidence(ProgressEvent::Termination(completion), evidence)
            .await
    }

    async fn record_release_pending(&self, outcome: ControlOutcome) -> DriverResult<()> {
        self.evidence(ProgressEvent::ReleasePending, outcome).await
    }

    async fn record_selection_released(&self, evidence: Value) -> DriverResult<()> {
        self.evidence(ProgressEvent::SelectionReleased, evidence)
            .await
    }

    async fn record_selection_cancelled(&self, evidence: Value) -> DriverResult<()> {
        self.evidence(ProgressEvent::SelectionCancelled, evidence)
            .await
    }
}

fn progress_error(code: u32) -> DriverError {
    match code {
        NG_STATUS_CONTROL_AUTHORITY_REVOKED => DriverError::ControlAuthorityRevoked,
        NG_STATUS_EXPIRED => DriverError::Timeout(Duration::ZERO),
        NG_STATUS_RESOURCE_LIMIT => DriverError::DataAdmission,
        NG_STATUS_CONFIGURATION | NG_STATUS_INVALID_BUFFER => {
            DriverError::ValidationError("Host rejected native control evidence".into())
        }
        NG_STATUS_CANCELLED | NG_STATUS_CONTROL_STATE | NG_STATUS_RESOURCE_RETIRED => {
            DriverError::InvalidStateError(
                "The original authority did not grant this control phase".into(),
            )
        }
        _ => DriverError::ExecutionError("Host control progress failed".into()),
    }
}
