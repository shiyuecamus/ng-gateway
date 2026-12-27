//! One installed southward driver and its original connection observations.

use super::native_models::{NativeAction, NativeDevice, NativePoint};
use crate::native_operation::{ComponentBackend, OperationScope};
use bytes::Bytes;
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    value::NGValue,
};
use ng_gateway_native::{
    factory::FactoryError,
    operation::{
        CollectionPrepareCall, LifecycleAction, NativeCollectionPlan, NativeObject, NativeOperation,
    },
    southward_control::{ControlInvocation, ControlRequest},
    southward_instance::SouthwardDeviceObjects,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, DataLease},
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::{
    allocation::Shared as SdkShared,
    capability::{Context, Reply},
    collection::{
        compiled::CompiledProtocolPlan, plan::CollectionPlan, CollectionContext, CollectionOutcome,
    },
    control::ControlBindingRequest,
    error::{DriverError, DriverResult},
    ffi::abi::{
        NgOperationKey, NG_STATUS_CAPABILITY_UNSUPPORTED, NG_STATUS_CONFIGURATION,
        NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
        NG_STATUS_RESOURCE_RETIRED, NG_STATUS_SHUTDOWN_INCOMPLETE,
    },
    ingress::IngressGeneration,
    southward::{
        concurrency::CollectorConcurrencyProfile, CollectItem, CollectionGroupKey, Driver,
        RuntimeDevice,
    },
    supervision::{
        observer::Observer,
        state::{ConnectionState, FailureReport, RetryBudgetSnapshot},
    },
};
use std::{
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    str as std_str,
    sync::Arc,
    time::Duration,
};
use tokio::sync::watch;
use watch::{Receiver, Sender};

#[derive(Clone)]
pub(crate) struct RuntimeDriver {
    backend: ComponentBackend<Shared<NativeDriver>, SdkShared<dyn Driver>>,
}

impl RuntimeDriver {
    pub(crate) fn fixture(driver: SdkShared<dyn Driver>) -> Self {
        Self {
            backend: ComponentBackend::Fixture(driver),
        }
    }

    pub(crate) fn backend(
        &self,
    ) -> ComponentBackend<&Shared<NativeDriver>, &SdkShared<dyn Driver>> {
        self.backend.as_ref()
    }

    pub(crate) fn collection_group_key(
        &self,
        device: &dyn RuntimeDevice,
    ) -> DriverResult<Option<CollectionGroupKey>> {
        match self.backend() {
            ComponentBackend::Native(driver) => {
                let device = device
                    .downcast_ref::<NativeDevice>()
                    .ok_or_else(foreign_model)?;
                driver
                    .object
                    .southward_collection_schedule(driver.generation(), Some(&device.model.raw))
                    .map(|(_, group)| group)
                    .map_err(driver_failure)
            }
            ComponentBackend::Fixture(driver) => Ok(driver.collection_group_key(device)),
        }
    }

    pub(crate) fn collector_concurrency_profile(
        &self,
    ) -> DriverResult<CollectorConcurrencyProfile> {
        match self.backend() {
            ComponentBackend::Native(driver) => driver
                .object
                .southward_collection_schedule(driver.generation(), None)
                .map(|(profile, _)| profile)
                .map_err(driver_failure),
            ComponentBackend::Fixture(driver) => Ok(driver.collector_concurrency_profile()),
        }
    }

    /// Query the active session's negotiated protocol capabilities (`None` before handshake).
    pub(crate) fn session_capabilities(
        &self,
        generation: IngressGeneration,
    ) -> DriverResult<Option<SessionCapabilities>> {
        match self.backend() {
            ComponentBackend::Native(driver) => driver
                .object
                .southward_session_capabilities(driver.generation(), generation)
                .map_err(driver_failure),
            ComponentBackend::Fixture(driver) => driver.session_capabilities(generation),
        }
    }

    /// Execute a compiled fixture protocol plan against per-tick dynamic context.
    pub(crate) async fn execute_fixture_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        match self.backend() {
            ComponentBackend::Fixture(driver) => driver.execute_compiled_plan(plan, context).await,
            ComponentBackend::Native(_) => Err(DriverError::InvalidStateError(
                "fixture plan executed against native driver".into(),
            )),
        }
    }

    pub(crate) fn same_instance(&self, other: &Self) -> bool {
        match (self.backend(), other.backend()) {
            (ComponentBackend::Native(left), ComponentBackend::Native(right)) => {
                Shared::ptr_eq(left, right)
            }
            (ComponentBackend::Fixture(left), ComponentBackend::Fixture(right)) => {
                SdkShared::ptr_eq(left, right)
            }
            _ => false,
        }
    }

    pub(crate) fn subscribe_connection_state(&self) -> Receiver<Arc<ConnectionState>> {
        match self.backend() {
            ComponentBackend::Native(driver) => driver.connection.clone(),
            ComponentBackend::Fixture(driver) => driver.subscribe_connection_state(),
        }
    }

    pub(crate) async fn start(&self) -> DriverResult<()> {
        match self.backend() {
            ComponentBackend::Native(driver) => driver.lifecycle(LifecycleAction::Start).await,
            ComponentBackend::Fixture(driver) => driver.start().await,
        }
    }

    pub(crate) async fn stop(&self) -> DriverResult<()> {
        match self.backend() {
            ComponentBackend::Native(driver) => driver.lifecycle(LifecycleAction::Stop).await,
            ComponentBackend::Fixture(driver) => driver.stop().await,
        }
    }

    pub(crate) async fn invoke_capability(
        &self,
        id: &str,
        request: Bytes,
        context: Context,
    ) -> DriverResult<Reply> {
        match self.backend() {
            ComponentBackend::Native(driver) => NativeOperation::invoke_capability(
                &driver.object,
                driver.key()?,
                id,
                request,
                context,
            )
            .await
            .map_err(|error| match error {
                FactoryError::Status(NG_STATUS_CAPABILITY_UNSUPPORTED) => {
                    DriverError::CapabilityNotSupported {
                        capability_id: id.into(),
                    }
                }
                error => driver_failure(error),
            }),
            ComponentBackend::Fixture(driver) => {
                driver.invoke_capability(id, request, context).await
            }
        }
    }
}

pub(crate) struct NativeDriver {
    original: ByteBudget,
    pub(crate) object: Shared<NativeObject>,
    scope: OperationScope,
    connection: Receiver<Arc<ConnectionState>>,
}

impl NativeDriver {
    pub(super) fn admit(
        original: &ByteBudget,
        object: Shared<NativeObject>,
        scope: OperationScope,
        connection: Receiver<Arc<ConnectionState>>,
    ) -> StdResult<RuntimeDriver> {
        Shared::try_new(original, || Self {
            original: original.clone(),
            object,
            scope,
            connection,
        })
        .map(|driver| RuntimeDriver {
            backend: ComponentBackend::Native(driver),
        })
    }

    pub(crate) fn key(&self) -> DriverResult<NgOperationKey> {
        self.scope
            .key()
            .map_err(|_| DriverError::ServiceUnavailable)
    }

    pub(crate) fn generation(&self) -> u64 {
        self.scope.generation().get()
    }

    pub(crate) fn control_request<'a>(
        &self,
        request: ControlBindingRequest<'a>,
        receiving: &DataLease,
    ) -> DriverResult<NativeControlRequest<'a>> {
        let (device, target) = match request {
            ControlBindingRequest::Method {
                device,
                action,
                arguments,
            } => {
                let action = action
                    .downcast_ref::<NativeAction>()
                    .ok_or_else(foreign_model)?;
                (
                    device,
                    NativeControlTarget::Method {
                        object: &action.model.raw,
                        arguments,
                    },
                )
            }
            ControlBindingRequest::Point {
                device,
                point,
                value,
            } => {
                let point = point
                    .downcast_ref::<NativePoint>()
                    .ok_or_else(foreign_model)?;
                (
                    device,
                    NativeControlTarget::Point {
                        object: &point.model.raw,
                        value,
                    },
                )
            }
            ControlBindingRequest::Action {
                device,
                action,
                parameters,
            } => {
                let action = action
                    .downcast_ref::<NativeAction>()
                    .ok_or_else(foreign_model)?;
                let values = Buffer::try_new(receiving.budget(), parameters.len(), |index| {
                    let (parameter, value) = &parameters[index];
                    (parameter.key(), value)
                })
                .map_err(|_| DriverError::DataAdmission)?;
                (
                    device,
                    NativeControlTarget::Action {
                        object: &action.model.raw,
                        values,
                    },
                )
            }
        };
        let device = device
            .downcast_ref::<NativeDevice>()
            .ok_or_else(foreign_model)?;
        Ok(NativeControlRequest {
            generation: self.generation(),
            device: &device.model.raw,
            target,
        })
    }

    pub(crate) fn prepare_collection(
        &self,
        items: &[CollectItem],
        expected: Arc<CollectionPlan>,
        generation: IngressGeneration,
        plan_key: CollectionPlanCacheKey,
        callback: &mut CollectionPrepareCall,
    ) -> DriverResult<Shared<NativeCollectionPlan>> {
        let original = &self.original;
        let mut devices = Buffer::try_with_capacity(original, items.len())
            .map_err(|_| DriverError::DataAdmission)?;
        for (device, types) in items {
            let device = device
                .downcast_ref::<NativeDevice>()
                .ok_or_else(foreign_model)?;
            let mut points = Buffer::try_with_capacity(original, types.len())
                .map_err(|_| DriverError::DataAdmission)?;
            for point in types.iter() {
                let point = point
                    .downcast_ref::<NativePoint>()
                    .ok_or_else(foreign_model)?;
                points
                    .try_push_with(|| point.model.raw.clone())
                    .map_err(|_| DriverError::DataAdmission)?;
            }
            devices
                .try_push_with(|| SouthwardDeviceObjects {
                    device: device.model.raw.clone(),
                    points,
                })
                .map_err(|_| DriverError::DataAdmission)?;
        }
        NativeCollectionPlan::prepare(
            self.object.clone(),
            self.generation(),
            generation,
            plan_key,
            &devices,
            expected,
            callback,
        )
        .map_err(driver_failure)
    }

    pub(crate) async fn collect(
        &self,
        plan: &Shared<NativeCollectionPlan>,
        context: &CollectionContext,
    ) -> DriverResult<Shared<NativeObject>> {
        let operation = NativeOperation::collect_southward(plan, self.key()?, context)
            .map_err(driver_failure)?;
        let result = operation.outcome().await;
        if result.detail_admission_failed {
            return Err(DriverError::DataAdmission);
        }
        if result.status != NG_STATUS_OK {
            let reason = result
                .detail
                .as_deref()
                .and_then(|value| std_str::from_utf8(value).ok())
                .map(str::to_owned);
            return Err(status_error(result.status, reason));
        }
        result.object.ok_or_else(|| {
            DriverError::ExecutionError("native collection returned no outcome".into())
        })
    }

    async fn lifecycle(&self, action: LifecycleAction) -> DriverResult<()> {
        let key = self.key()?;
        // SAFETY: The actual channel owner retains the driver through joined stop or quarantine.
        let operation =
            unsafe { NativeOperation::southward_lifecycle(self.object.clone(), key, action) }
                .map_err(driver_failure)?;
        let receipt = operation.outcome().await;
        if receipt.status == NG_STATUS_OK {
            return Ok(());
        }
        if receipt.detail_admission_failed {
            return Err(DriverError::DataAdmission);
        }
        let detail = receipt
            .detail
            .as_deref()
            .and_then(|bytes| std_str::from_utf8(bytes).ok())
            .map(str::to_owned);
        Err(status_error(receipt.status, detail))
    }
}

pub(crate) struct NativeControlRequest<'a> {
    generation: u64,
    device: &'a NativeObject,
    target: NativeControlTarget<'a>,
}

enum NativeControlTarget<'a> {
    Method {
        object: &'a NativeObject,
        arguments: &'a [ng_gateway_models::control::method::MethodInput],
    },
    Point {
        object: &'a NativeObject,
        value: &'a NGValue,
    },
    Action {
        object: &'a NativeObject,
        values: Buffer<(&'a str, &'a NGValue)>,
    },
}

impl NativeControlRequest<'_> {
    pub(crate) fn view(&self) -> ControlRequest<'_> {
        let invocation = match &self.target {
            NativeControlTarget::Method { object, arguments } => ControlInvocation::Method {
                action: object,
                arguments,
            },
            NativeControlTarget::Point { object, value } => ControlInvocation::Point {
                point: object,
                value,
            },
            NativeControlTarget::Action { object, values } => ControlInvocation::Action {
                action: object,
                parameters: values,
            },
        };
        ControlRequest {
            generation: self.generation,
            device: self.device,
            invocation,
        }
    }
}

fn foreign_model() -> DriverError {
    DriverError::ConfigurationError(
        "southward model belongs to another runtime representation".into(),
    )
}

pub(crate) fn driver_failure(error: FactoryError) -> DriverError {
    match error {
        FactoryError::Status(status) => status_error(status, None),
        FactoryError::Io(error) if error.kind() == StdErrorKind::OutOfMemory => {
            DriverError::DataAdmission
        }
        other => DriverError::ExecutionError(other.to_string()),
    }
}

pub(crate) fn status_error(status: u32, detail: Option<String>) -> DriverError {
    let detail = || detail.unwrap_or_else(|| format!("native southward status {status}"));
    match status {
        NG_STATUS_RESOURCE_LIMIT => DriverError::DataAdmission,
        NG_STATUS_RESOURCE_RETIRED => DriverError::ServiceUnavailable,
        NG_STATUS_EXPIRED => DriverError::Timeout(Duration::ZERO),
        NG_STATUS_CONFIGURATION | NG_STATUS_INVALID_BUFFER => {
            DriverError::ConfigurationError(detail())
        }
        NG_STATUS_SHUTDOWN_INCOMPLETE => DriverError::ShutdownIncomplete { reason: detail() },
        _ => DriverError::ExecutionError(detail()),
    }
}

pub(super) struct ObservedDriver {
    pub(super) observer: Arc<dyn Observer>,
    pub(super) state: Sender<Arc<ConnectionState>>,
}

impl Observer for ObservedDriver {
    fn on_state(&self, state: &ConnectionState) {
        self.observer.on_state(state);
        self.state.send_replace(Arc::new(state.clone()));
    }

    fn on_failure(&self, report: &FailureReport) {
        self.observer.on_failure(report);
    }

    fn on_backoff(&self, delay: Duration, budget: &RetryBudgetSnapshot) {
        self.observer.on_backoff(delay, budget);
    }
}
