//! Serve the real registered control's original host progress and grants.

use crate::{budget::HostBudgetProvider, endpoint::Endpoint};
use ng_gateway_domain::json_copy::{self, CopyError};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use ng_gateway_sdk::{
    admission::ByteBudget as SdkBudget,
    control::{ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    ffi::{
        abi::{
            NgHostControlProgress, NgOperationHandle, NgOperationRequest, NG_STATUS_CANCELLED,
            NG_STATUS_CONFIGURATION, NG_STATUS_CONTROL_AUTHORITY_REVOKED, NG_STATUS_CONTROL_STATE,
            NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
            NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
        },
        control_progress::ProgressEvent,
        operation::{self, AcknowledgementMode, Reply},
    },
};
use std::{
    ffi::c_void,
    io::Result as StdResult,
    num::NonZeroU64,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
};
use tokio::runtime::Handle;

/// The host's control authorization with its original receiving capability.
pub type HostControlContext = ControlContext<Shared<DataLease>>;

struct Installed {
    context: Shared<HostControlContext>,
    operations: SdkBudget,
    generation: NonZeroU64,
    max_evidence_bytes: NonZeroU64,
    runtime: Handle,
}

/// Publish a capability scoped to one already registered control operation.
pub struct ControlProgressProvider {
    endpoint: Endpoint<Installed>,
}

impl ControlProgressProvider {
    /// Hold the actual original control capability until its native progress owner retires.
    pub fn new(
        runtime: Handle,
        context: Shared<HostControlContext>,
        generation: NonZeroU64,
        max_evidence_bytes: NonZeroU64,
    ) -> StdResult<Self> {
        let original = context.receiving().budget().clone();
        let operations = HostBudgetProvider::retained_sdk(&original)?;
        let endpoint = Endpoint::new(&original, || Installed {
            context,
            operations,
            generation,
            max_evidence_bytes,
            runtime,
        })?;
        Ok(Self { endpoint })
    }

    /// Borrow this one operation's callbacks through the exact original retain.
    pub fn callbacks(&self) -> NgHostControlProgress {
        let installed = self.endpoint.value();
        NgHostControlProgress {
            owner: self.endpoint.callbacks(),
            generation: installed.generation.get(),
            max_evidence_bytes: installed.max_evidence_bytes.get(),
            start: Some(start),
            cancel: Some(operation::cancel),
            release: Some(operation::release),
        }
    }

    /// Close preflight and dispatch while retained native work can report observed evidence.
    pub fn close(&self) {
        self.endpoint.close();
    }
}

unsafe extern "C" fn start(
    context: *mut c_void,
    request: NgOperationRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The caller lends the operation output exclusively through admission.
    unsafe { output.write(ptr::null_mut()) };
    let Ok(event) = ProgressEvent::try_from(request.operation) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let cancelable = event.may_cancel_waiter();
    if request
        .input
        .objects
        .iter()
        .any(|object| !object.is_absent())
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    let bytes = request.input.bytes;
    if matches!(event, ProgressEvent::Dispatch(_)) {
        if !bytes.is_absent() {
            return NG_STATUS_INVALID_BUFFER;
        }
    } else if bytes.data.is_null() || bytes.len == 0 {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The native caller keeps the exact original host context retained.
    let installed = unsafe {
        if cancelable {
            Endpoint::<Installed>::accepting(context)
        } else {
            Endpoint::<Installed>::retained(context)
        }
    };
    let Some(installed) = installed else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    if request.key.generation != installed.generation.get() {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    if bytes.len > installed.max_evidence_bytes.get() {
        return NG_STATUS_CONFIGURATION;
    }
    let accepted = catch_unwind(AssertUnwindSafe(|| {
        let context = installed.context.clone();
        let budget = &installed.operations;
        if cancelable {
            // SAFETY: The original control remains retained through the admitted callback worker.
            unsafe {
                operation::start(
                    &installed.runtime,
                    budget,
                    request,
                    output,
                    AcknowledgementMode::Direct,
                    move |input, cancel| async move {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => Reply::status(NG_STATUS_CANCELLED),
                            result = apply(&context, event, input.bytes()) => disposition(result),
                        }
                    },
                )
            }
        } else {
            // SAFETY: An admitted already-observed result keeps its original owner to durable disposition.
            unsafe {
                operation::start_durable(
                    &installed.runtime,
                    budget,
                    request,
                    output,
                    move |input| async move { disposition(apply(&context, event, input.bytes()).await) },
                )
            }
        }
    }));
    accepted.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

async fn apply(
    context: &HostControlContext,
    event: ProgressEvent,
    bytes: &[u8],
) -> DriverResult<()> {
    if let ProgressEvent::Dispatch(phase) = event {
        return context.before_send(phase).await;
    }
    let evidence =
        json_copy::parse_slice(context.receiving(), bytes).map_err(|error| match error {
            CopyError::Capacity => DriverError::DataAdmission,
            CopyError::Json(_) => {
                DriverError::ValidationError("Invalid native control evidence".into())
            }
        })?;
    evidence
        .consume(|evidence| async move {
            match event {
                ProgressEvent::Preflight => context.validate_completion_evidence(evidence).await,
                ProgressEvent::Selected => context.selected(evidence).await,
                ProgressEvent::AwaitingTermination => context.awaiting_termination(evidence).await,
                ProgressEvent::Termination(completion) => {
                    context.terminated(completion, evidence).await
                }
                ProgressEvent::ReleasePending => {
                    let outcome: ControlOutcome =
                        serde_json::from_value(evidence).map_err(|_| {
                            DriverError::ValidationError(
                                "Invalid native release-pending evidence".into(),
                            )
                        })?;
                    context.release_pending(outcome).await
                }
                ProgressEvent::SelectionReleased => context.selection_released(evidence).await,
                ProgressEvent::SelectionCancelled => context.selection_cancelled(evidence).await,
                ProgressEvent::Dispatch(_) => Err(DriverError::DataAdmission),
            }
        })
        .await
}

fn disposition(result: DriverResult<()>) -> Reply {
    let status = match result {
        Ok(()) => NG_STATUS_OK,
        Err(DriverError::ControlAuthorityRevoked) => NG_STATUS_CONTROL_AUTHORITY_REVOKED,
        Err(DriverError::Timeout(_)) => NG_STATUS_EXPIRED,
        Err(DriverError::ResourceExhausted { .. } | DriverError::DataAdmission) => {
            NG_STATUS_RESOURCE_LIMIT
        }
        Err(DriverError::ValidationError(_) | DriverError::ConfigurationError(_)) => {
            NG_STATUS_CONFIGURATION
        }
        Err(DriverError::InvalidStateError(_)) => NG_STATUS_CONTROL_STATE,
        Err(DriverError::ServiceUnavailable) => NG_STATUS_RESOURCE_RETIRED,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    };
    Reply::status(status)
}
