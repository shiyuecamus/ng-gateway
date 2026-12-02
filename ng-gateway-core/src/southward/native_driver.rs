//! One installed southward driver and its original connection observations.

use super::native_models::{NativeAction, NativeDevice, NativePoint};
use crate::native_operation::OperationScope;
use ng_gateway_models::value::NGValue;
use ng_gateway_native::{
    factory::FactoryError,
    operation::{LifecycleAction, NativeCollectionPlan, NativeObject, NativeOperation},
    southward_control::{ControlInvocation, ControlRequest},
    southward_instance::SouthwardDeviceObjects,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, DataLease},
    allocation::{Buffer, Shared},
};
#[cfg(test)]
use ng_gateway_sdk::{allocation::Shared as SdkShared, southward::Driver};
use ng_gateway_sdk::{
    capability::{Context, Reply},
    collection::{plan::CollectionPlan, CollectionContext},
    control::ControlBindingRequest,
    error::{DriverError, DriverResult},
    ffi::abi::{
        NgOperationKey, NG_STATUS_CAPABILITY_UNSUPPORTED, NG_STATUS_CONFIGURATION,
        NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
        NG_STATUS_RESOURCE_RETIRED, NG_STATUS_SHUTDOWN_INCOMPLETE,
    },
    southward::{
        concurrency::CollectorConcurrencyProfile, CollectItem, CollectionGroupKey, RuntimeDevice,
    },
    supervision::{
        observer::Observer,
        state::{ConnectionState, FailureReport, RetryBudgetSnapshot},
    },
};
use std::{io, sync::Arc, time::Duration};
use tokio::sync::watch;

#[derive(Clone)]
pub(crate) enum RuntimeDriver {
    Native(Shared<NativeDriver>),
    #[cfg(test)]
    Linked(SdkShared<dyn Driver>),
}

impl RuntimeDriver {
    pub(crate) fn collection_group_key(
        &self,
        device: &dyn RuntimeDevice,
    ) -> DriverResult<Option<CollectionGroupKey>> {
        match self {
            Self::Native(driver) => {
                let device = device
                    .downcast_ref::<NativeDevice>()
                    .ok_or_else(foreign_model)?;
                driver
                    .object
                    .southward_collection_schedule(driver.generation(), Some(&device.model.raw))
                    .map(|(_, group)| group)
                    .map_err(driver_failure)
            }
            #[cfg(test)]
            Self::Linked(driver) => Ok(driver.collection_group_key(device)),
        }
    }

    pub(crate) fn collector_concurrency_profile(
        &self,
    ) -> DriverResult<CollectorConcurrencyProfile> {
        match self {
            Self::Native(driver) => driver
                .object
                .southward_collection_schedule(driver.generation(), None)
                .map(|(profile, _)| profile)
                .map_err(driver_failure),
            #[cfg(test)]
            Self::Linked(driver) => Ok(driver.collector_concurrency_profile()),
        }
    }

    pub(crate) fn same_instance(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Native(left), Self::Native(right)) => Shared::ptr_eq(left, right),
            #[cfg(test)]
            (Self::Linked(left), Self::Linked(right)) => SdkShared::ptr_eq(left, right),
            #[cfg(test)]
            _ => false,
        }
    }

    pub(crate) fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>> {
        match self {
            Self::Native(driver) => driver.connection.clone(),
            #[cfg(test)]
            Self::Linked(driver) => driver.subscribe_connection_state(),
        }
    }

    pub(crate) async fn start(&self) -> DriverResult<()> {
        match self {
            Self::Native(driver) => driver.lifecycle(LifecycleAction::Start).await,
            #[cfg(test)]
            Self::Linked(driver) => driver.start().await,
        }
    }

    pub(crate) async fn stop(&self) -> DriverResult<()> {
        match self {
            Self::Native(driver) => driver.lifecycle(LifecycleAction::Stop).await,
            #[cfg(test)]
            Self::Linked(driver) => driver.stop().await,
        }
    }

    pub(crate) async fn invoke_capability(
        &self,
        id: &str,
        request: bytes::Bytes,
        context: Context,
    ) -> DriverResult<Reply> {
        match self {
            Self::Native(driver) => NativeOperation::invoke_capability(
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
            #[cfg(test)]
            Self::Linked(driver) => driver.invoke_capability(id, request, context).await,
        }
    }
}

pub(crate) struct NativeDriver {
    original: ByteBudget,
    pub(crate) object: Shared<NativeObject>,
    scope: OperationScope,
    connection: watch::Receiver<Arc<ConnectionState>>,
}

impl NativeDriver {
    pub(super) fn admit(
        original: &ByteBudget,
        object: Shared<NativeObject>,
        scope: OperationScope,
        connection: watch::Receiver<Arc<ConnectionState>>,
    ) -> io::Result<RuntimeDriver> {
        Shared::try_new(original, || Self {
            original: original.clone(),
            object,
            scope,
            connection,
        })
        .map(RuntimeDriver::Native)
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
        #[cfg(feature = "phase01-observation")]
        callback: &mut ng_gateway_native::operation::CollectionPrepareCall,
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
            &devices,
            expected,
            #[cfg(feature = "phase01-observation")]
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
                .and_then(|value| std::str::from_utf8(value).ok())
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
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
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
        FactoryError::Io(error) if error.kind() == io::ErrorKind::OutOfMemory => {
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
    pub(super) state: watch::Sender<Arc<ConnectionState>>,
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
