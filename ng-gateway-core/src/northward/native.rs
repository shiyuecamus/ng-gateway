//! Original operation identities and configuration conversion for installed northern images.

use super::latest_delivery::DeliveryFailure;
use crate::native_operation::{ComponentBackend, OperationScope};
use bytes::Bytes;
use ng_gateway_domain::error::{NGError, NGResult};
use ng_gateway_native::{
    factory::{FactoryError, NativeFactory},
    operation::{LifecycleAction, NativeObject, NativeOperation, OperationOutcome},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
};
use ng_gateway_sdk::{
    allocation::Shared as SdkShared,
    capability::{Context, Reply},
    delivery::{DeliveryError, DeliveryReceipt, DeliveryRequest},
    error::{NorthwardError, NorthwardResult},
    ffi::abi::{
        NG_STATUS_CANCELLED, NG_STATUS_CAPABILITY_UNSUPPORTED, NG_STATUS_CONFIGURATION,
        NG_STATUS_DELIVERY_CAPACITY_INPUT, NG_STATUS_DELIVERY_CAPACITY_OTHER,
        NG_STATUS_DELIVERY_DISCONNECTED, NG_STATUS_DELIVERY_PAYLOAD,
        NG_STATUS_DELIVERY_UNSENT_TOO_LARGE, NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER,
        NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
        NG_STATUS_SHUTDOWN_INCOMPLETE,
    },
    northward::Plugin,
};
use serde_json::Value;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind},
    str as std_str,
    time::Instant,
};
use tokio::time;
use tracing::debug;

/// The issuing image is the sole production owner of the executable application.
#[derive(Clone)]
pub(super) struct AppInstance(ComponentBackend<Shared<NativeApp>, SdkShared<dyn Plugin>>);

impl AppInstance {
    pub(super) fn fixture(plugin: SdkShared<dyn Plugin>) -> Self {
        Self(ComponentBackend::Fixture(plugin))
    }

    pub(super) fn backend(&self) -> ComponentBackend<&Shared<NativeApp>, &SdkShared<dyn Plugin>> {
        self.0.as_ref()
    }

    pub(super) async fn start(&self) -> NorthwardResult<()> {
        match self.backend() {
            ComponentBackend::Native(native) => native.lifecycle(LifecycleAction::Start).await,
            ComponentBackend::Fixture(plugin) => plugin.start().await,
        }
    }

    pub(super) async fn stop(&self) -> NorthwardResult<()> {
        match self.backend() {
            ComponentBackend::Native(native) => native.lifecycle(LifecycleAction::Stop).await,
            ComponentBackend::Fixture(plugin) => plugin.stop().await,
        }
    }

    pub(super) async fn invoke_capability(
        &self,
        id: &str,
        bytes: Bytes,
        context: Context,
    ) -> NorthwardResult<Reply> {
        match self.backend() {
            ComponentBackend::Native(native) => {
                let key = native.scope.key().map_err(operation_id_error)?;
                NativeOperation::invoke_capability(&native.object, key, id, bytes, context)
                    .await
                    .map_err(|error| match error {
                        FactoryError::Status(NG_STATUS_CAPABILITY_UNSUPPORTED) => {
                            NorthwardError::CapabilityNotSupported {
                                capability_id: id.into(),
                            }
                        }
                        error => factory_failure(error),
                    })
            }
            ComponentBackend::Fixture(plugin) => plugin.invoke_capability(id, bytes, context).await,
        }
    }
}

pub(super) struct NativeApp {
    original: ByteBudget,
    object: Shared<NativeObject>,
    scope: OperationScope,
}

impl NativeApp {
    pub(super) fn admit(
        original: &ByteBudget,
        object: Shared<NativeObject>,
        scope: OperationScope,
    ) -> NGResult<AppInstance> {
        Shared::try_new(original, || Self {
            original: original.clone(),
            object,
            scope,
        })
        .map(|native| AppInstance(ComponentBackend::Native(native)))
        .map_err(NGError::from)
    }

    async fn lifecycle(&self, action: LifecycleAction) -> NorthwardResult<()> {
        let key = self.scope.key().map_err(operation_id_error)?;
        // SAFETY: AppActor retains this exact application through joined stop or quarantine.
        let operation =
            unsafe { NativeOperation::northward_lifecycle(self.object.clone(), key, action) }
                .map_err(factory_failure)?;
        let outcome = operation.outcome().await;
        if outcome.status == NG_STATUS_OK {
            Ok(())
        } else {
            Err(operation_failure(outcome.status, message(&outcome)))
        }
    }

    pub(super) async fn deliver(
        &self,
        request: DeliveryRequest,
    ) -> Result<DeliveryReceipt, DeliveryFailure> {
        if request.fencing.app_instance_id == 0 {
            return Err(DeliveryError::ConfigurationRejected(
                "native northward delivery requires a nonzero app_instance_id".into(),
            )
            .into());
        }
        let id = request.delivery_id;
        let fencing = request.fencing;
        debug!(
            delivery_id = %id,
            app_instance_id = fencing.app_instance_id,
            sink_session_generation = fencing.sink_session_generation.get(),
            route_generation = fencing.route_generation.get(),
            repair_generation = fencing.repair_generation.get(),
            "Submitting native northward delivery"
        );
        let key = self.scope.key().map_err(|_| DeliveryError::Cancelled)?;
        let submit = NativeOperation::submit_northward_delivery(
            self.object.clone(),
            key,
            &request,
            self.original.limit(),
        )
        .map_err(|error| self.delivery_start_failure(error))?;
        let outcome = self.delivery_outcome(submit.outcome().await)?;
        let ticket = outcome.object.ok_or_else(|| {
            DeliveryError::ConfigurationRejected("native admission returned no ticket".into())
        })?;
        drop(submit);
        let key = self.scope.key().map_err(|_| DeliveryError::Cancelled)?;
        let wait = NativeOperation::wait_for_northward_delivery(ticket, key)
            .map_err(|error| self.delivery_start_failure(error))?;
        let outcome = self.delivery_outcome(wait.outcome().await)?;
        let receipt = outcome
            .confirmation
            .filter(|receipt| receipt.delivery_id == id)
            .ok_or_else(|| {
                DeliveryError::ConfigurationRejected(
                    "native receipt returned a different delivery identity".into(),
                )
            })?;
        debug!(
            delivery_id = %receipt.delivery_id,
            app_instance_id = fencing.app_instance_id,
            sink_session_generation = fencing.sink_session_generation.get(),
            route_generation = fencing.route_generation.get(),
            repair_generation = fencing.repair_generation.get(),
            confirmation = ?receipt.confirmation,
            "Native northward delivery ticket confirmed"
        );
        Ok(receipt)
    }

    fn delivery_start_failure(&self, error: FactoryError) -> DeliveryFailure {
        match error {
            FactoryError::Status(status) => self.delivery_failure(status, None),
            FactoryError::Io(error) if error.kind() == StdErrorKind::OutOfMemory => {
                DeliveryError::ReceivingCapacity { kind: error.kind() }.into()
            }
            other => self.delivery_failure(NG_STATUS_INVALID_BUFFER, Some(&other.to_string())),
        }
    }

    fn delivery_outcome(
        &self,
        outcome: OperationOutcome,
    ) -> Result<OperationOutcome, DeliveryFailure> {
        if outcome.detail_admission_failed {
            return Err(DeliveryError::ReceivingCapacity {
                kind: StdErrorKind::OutOfMemory,
            }
            .into());
        }
        if outcome.status == NG_STATUS_OK {
            return Ok(outcome);
        }
        let detail = outcome
            .detail
            .as_deref()
            .and_then(|bytes| std_str::from_utf8(bytes).ok());
        Err(self.delivery_failure(outcome.status, detail))
    }

    fn delivery_failure(&self, status: u32, detail: Option<&str>) -> DeliveryFailure {
        match status {
            NG_STATUS_RESOURCE_LIMIT => DeliveryError::ReceivingCapacity {
                kind: StdErrorKind::OutOfMemory,
            },
            NG_STATUS_DELIVERY_CAPACITY_INPUT => DeliveryError::ReceivingCapacity {
                kind: StdErrorKind::InvalidInput,
            },
            NG_STATUS_DELIVERY_CAPACITY_OTHER => DeliveryError::ReceivingCapacity {
                kind: StdErrorKind::Other,
            },
            NG_STATUS_DELIVERY_UNSENT_TOO_LARGE => DeliveryError::UnsentPayloadTooLarge,
            NG_STATUS_DELIVERY_DISCONNECTED | NG_STATUS_RESOURCE_RETIRED => {
                DeliveryError::Disconnected
            }
            NG_STATUS_EXPIRED => DeliveryError::TimedOut,
            NG_STATUS_CANCELLED => DeliveryError::Cancelled,
            _ => {
                let Ok(receiving) = Shared::try_new(&self.original, || {
                    DataLease::from(ByteLease::new(self.original.clone()))
                }) else {
                    return DeliveryError::ReceivingCapacity {
                        kind: StdErrorKind::OutOfMemory,
                    }
                    .into();
                };
                let detail = match detail {
                    Some(detail) => receiving.format(format_args!("{detail}")),
                    None => receiving.format(format_args!("native northward status {status}")),
                };
                let detail = match detail {
                    Ok(detail) => detail,
                    Err(error) => {
                        return DeliveryError::ReceivingCapacity { kind: error.kind() }.into()
                    }
                };
                let error = match status {
                    NG_STATUS_DELIVERY_PAYLOAD => DeliveryError::PayloadRejected(detail),
                    NG_STATUS_INVALID_BUFFER | NG_STATUS_CONFIGURATION => {
                        DeliveryError::ConfigurationRejected(detail)
                    }
                    _ => DeliveryError::Transient(detail),
                };
                return DeliveryFailure::received(error, receiving);
            }
        }
        .into()
    }
}

fn operation_id_error(error: NGError) -> NorthwardError {
    NorthwardError::RuntimeError {
        reason: error.to_string(),
    }
}

fn factory_failure(error: FactoryError) -> NorthwardError {
    match error {
        FactoryError::Status(status) => operation_failure(status, None),
        FactoryError::Io(error) if error.kind() == StdErrorKind::OutOfMemory => {
            NorthwardError::MemoryAdmission { kind: error.kind() }
        }
        other => NorthwardError::RuntimeError {
            reason: other.to_string(),
        },
    }
}

fn operation_failure(status: u32, detail: Option<String>) -> NorthwardError {
    let message = || detail.unwrap_or_else(|| format!("native northward status {status}"));
    match status {
        NG_STATUS_RESOURCE_LIMIT => NorthwardError::ResourceExhausted {
            resource: "native northward operation".into(),
        },
        NG_STATUS_RESOURCE_RETIRED | NG_STATUS_DELIVERY_DISCONNECTED => {
            NorthwardError::NotConnected
        }
        NG_STATUS_EXPIRED => NorthwardError::Timeout {
            timeout_ms: 0,
            operation: "native northward operation".into(),
        },
        NG_STATUS_INVALID_BUFFER | NG_STATUS_CONFIGURATION => {
            NorthwardError::ConfigurationError { message: message() }
        }
        NG_STATUS_SHUTDOWN_INCOMPLETE => NorthwardError::ShutdownIncomplete { reason: message() },
        _ => NorthwardError::RuntimeError { reason: message() },
    }
}

fn message(outcome: &OperationOutcome) -> Option<String> {
    outcome
        .detail
        .as_deref()
        .and_then(|bytes| std_str::from_utf8(bytes).ok())
        .map(str::to_owned)
}

impl OperationScope {
    pub(super) async fn convert(
        &self,
        factory: &NativeFactory,
        configuration: &Value,
        deadline: Option<Instant>,
    ) -> NGResult<Shared<NativeObject>> {
        if deadline.is_some_and(|deadline| deadline <= Instant::now()) {
            return Err(NGError::ServiceUnavailable);
        }
        let operation = factory
            .start_configuration(self.key()?, configuration)
            .map_err(configuration_start_error)?;
        let outcome = configuration_outcome(operation, deadline).await?;
        outcome.object.ok_or_else(|| {
            NGError::ConfigurationError("native plugin conversion returned no configuration".into())
        })
    }
}

pub(super) fn configuration_start_error(error: FactoryError) -> NGError {
    match error {
        FactoryError::Status(NG_STATUS_RESOURCE_LIMIT) => {
            IoError::from(StdErrorKind::OutOfMemory).into()
        }
        FactoryError::Status(NG_STATUS_RESOURCE_RETIRED) => NGError::ServiceUnavailable,
        FactoryError::Io(error) => error.into(),
        error => NGError::ConfigurationError(error.to_string()),
    }
}

pub(super) async fn configuration_outcome(
    operation: NativeOperation,
    deadline: Option<Instant>,
) -> NGResult<OperationOutcome> {
    let outcome = match deadline {
        Some(deadline) => time::timeout_at(deadline.into(), operation.outcome())
            .await
            .map_err(|_| NGError::ServiceUnavailable)?,
        None => operation.outcome().await,
    };
    if outcome.status == NG_STATUS_OK {
        return Ok(outcome);
    }
    if outcome.detail_admission_failed || outcome.status == NG_STATUS_RESOURCE_LIMIT {
        return Err(IoError::from(StdErrorKind::OutOfMemory).into());
    }
    if outcome.status == NG_STATUS_RESOURCE_RETIRED {
        return Err(NGError::ServiceUnavailable);
    }
    let message = outcome
        .detail
        .as_deref()
        .and_then(|bytes| std_str::from_utf8(bytes).ok())
        .map_or_else(
            || format!("native northward status {}", outcome.status),
            str::to_owned,
        );
    Err(NGError::ConfigurationError(message))
}
