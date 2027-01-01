//! Host-local views of the opaque models that a native driver actually converted.

use crate::native_operation::ComponentBackend;
use ng_gateway_domain::error::{engineering::EngineeringError, NGError, NGResult};
use ng_gateway_models::{
    control::method::ActionTarget,
    key::SnapshotScope,
    sample::FeedbackBasis,
    value::{data_type::DataType, range::NumericBound},
};
use ng_gateway_native::{
    driver_properties::{DriverProperties, Properties},
    factory::{DriverConfiguration, FactoryError, NativeFactory},
    operation::NativeObject,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::{
    ffi::abi::{NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED},
    ffi::driver_properties::{self as properties, ParameterDefault},
    southward::{
        model::ConnectionPolicy,
        types::{AccessMode, DataPointType, ReportType, Status},
        RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    transform::Transform,
};
use properties::{Action, Channel, Device, Parameter, Point};
use serde_json::Value;
use std::{
    alloc::Layout,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    str as std_str,
    sync::Arc,
};

#[derive(Debug)]
pub(super) struct NativeModel<T: 'static> {
    pub(super) raw: Shared<NativeObject>,
    fields: Shared<T>,
}

impl<T: 'static> NativeModel<T> {
    fn new(
        raw: Shared<NativeObject>,
        projected: Shared<DriverProperties>,
        select: impl for<'a> FnOnce(&'a Properties) -> Option<&'a T>,
    ) -> NGResult<Self> {
        let fields = projected.try_map(|owner| select(owner.value()).ok_or_else(wrong_role))?;
        Ok(Self { raw, fields })
    }
}

/// Channel metadata used by Core. Protocol configuration stays in the issuing image.
#[derive(Debug)]
pub(crate) struct RuntimeChannelView {
    owner: ComponentBackend<NativeModel<Channel>, Arc<dyn RuntimeChannel>>,
    _arc: Option<ByteLease>,
}

impl RuntimeChannelView {
    pub(super) fn native(
        original: &ByteBudget,
        raw: Shared<NativeObject>,
        projected: Shared<DriverProperties>,
    ) -> NGResult<Arc<Self>> {
        let credit = reserve_arc::<Self>(original)?;
        let model = NativeModel::new(raw, projected, |view| match view {
            Properties::Channel(value) => Some(value),
            _ => None,
        })?;
        Ok(Arc::new(Self {
            owner: ComponentBackend::Native(model),
            _arc: Some(credit),
        }))
    }

    pub(crate) fn from_linked(channel: Arc<dyn RuntimeChannel>) -> Arc<Self> {
        Arc::new(Self {
            owner: ComponentBackend::Fixture(channel),
            _arc: None,
        })
    }

    pub(super) fn raw(&self) -> NGResult<&Shared<NativeObject>> {
        match &self.owner {
            ComponentBackend::Native(native) => Ok(&native.raw),
            ComponentBackend::Fixture(_) => Err(wrong_role()),
        }
    }

    pub(super) fn linked(&self) -> NGResult<&Arc<dyn RuntimeChannel>> {
        match &self.owner {
            ComponentBackend::Fixture(linked) => Ok(linked),
            ComponentBackend::Native(_) => Err(wrong_role()),
        }
    }

    pub fn id(&self) -> i32 {
        match &self.owner {
            ComponentBackend::Native(model) => model.fields.id,
            ComponentBackend::Fixture(model) => model.id(),
        }
    }

    pub fn name(&self) -> &str {
        match &self.owner {
            ComponentBackend::Native(model) => &model.fields.name,
            ComponentBackend::Fixture(model) => model.name(),
        }
    }

    pub fn driver_id(&self) -> i32 {
        match &self.owner {
            ComponentBackend::Native(model) => model.fields.driver_id,
            ComponentBackend::Fixture(model) => model.driver_id(),
        }
    }

    pub fn report_type(&self) -> ReportType {
        match &self.owner {
            ComponentBackend::Native(model) => model.fields.report_type,
            ComponentBackend::Fixture(model) => model.report_type(),
        }
    }

    pub fn period(&self) -> Option<u32> {
        match &self.owner {
            ComponentBackend::Native(model) => model.fields.period,
            ComponentBackend::Fixture(model) => model.period(),
        }
    }

    pub fn status(&self) -> Status {
        match &self.owner {
            ComponentBackend::Native(model) => model.fields.status,
            ComponentBackend::Fixture(model) => model.status(),
        }
    }

    pub fn connection_policy(&self) -> &ConnectionPolicy {
        match &self.owner {
            ComponentBackend::Native(model) => &model.fields.connection_policy,
            ComponentBackend::Fixture(model) => model.connection_policy(),
        }
    }

    pub fn collectable(&self) -> bool {
        match &self.owner {
            ComponentBackend::Native(model) => model.fields.collectable,
            ComponentBackend::Fixture(model) => model.collectable(),
        }
    }
}

#[derive(Debug)]
pub(super) struct NativeDevice {
    pub(super) model: NativeModel<Device>,
    _arc: ByteLease,
}

impl NativeDevice {
    pub(super) fn new(
        original: &ByteBudget,
        raw: Shared<NativeObject>,
        projected: Shared<DriverProperties>,
    ) -> NGResult<Arc<Self>> {
        let _arc = reserve_arc::<Self>(original)?;
        let model = NativeModel::new(raw, projected, |view| match view {
            Properties::Device(value) => Some(value),
            _ => None,
        })?;
        Ok(Arc::new(Self { model, _arc }))
    }
}

impl RuntimeDevice for NativeDevice {
    fn id(&self) -> i32 {
        self.model.fields.id
    }
    fn device_name(&self) -> &str {
        &self.model.fields.device_name
    }
    fn device_type(&self) -> &str {
        &self.model.fields.device_type
    }
    fn channel_id(&self) -> i32 {
        self.model.fields.channel_id
    }
    fn status(&self) -> Status {
        self.model.fields.status
    }
}

#[derive(Debug)]
pub(super) struct NativePoint {
    pub(super) model: NativeModel<Point>,
    transform: Transform,
    _arc: ByteLease,
}

impl NativePoint {
    pub(super) fn new(
        original: &ByteBudget,
        raw: Shared<NativeObject>,
        projected: Shared<DriverProperties>,
    ) -> NGResult<Arc<Self>> {
        let _arc = reserve_arc::<Self>(original)?;
        let model = NativeModel::new(raw, projected, |view| match view {
            Properties::Point(value) => Some(value),
            _ => None,
        })?;
        let transform = Transform::from(&model.fields.transform);
        Ok(Arc::new(Self {
            model,
            transform,
            _arc,
        }))
    }
}

impl RuntimePoint for NativePoint {
    fn feedback_basis(&self) -> Option<FeedbackBasis> {
        self.model.fields.feedback_basis
    }

    fn id(&self) -> i32 {
        self.model.fields.id
    }
    fn device_id(&self) -> i32 {
        self.model.fields.device_id
    }
    fn name(&self) -> &str {
        &self.model.fields.name
    }
    fn key(&self) -> &str {
        &self.model.fields.key
    }
    fn r#type(&self) -> DataPointType {
        self.model.fields.kind
    }
    fn snapshot_scope(&self) -> SnapshotScope {
        self.model.fields.scope
    }
    fn data_type(&self) -> DataType {
        self.model.fields.data_type
    }
    fn access_mode(&self) -> AccessMode {
        self.model.fields.access_mode
    }
    fn unit(&self) -> Option<&str> {
        self.model.fields.unit.as_deref()
    }
    fn min_value(&self) -> Option<NumericBound> {
        self.model.fields.bounds.minimum
    }
    fn max_value(&self) -> Option<NumericBound> {
        self.model.fields.bounds.maximum
    }
    fn transform(&self) -> &Transform {
        &self.transform
    }
    fn wire_data_type(&self) -> DataType {
        self.model.fields.wire_type
    }
    fn logical_data_type(&self) -> DataType {
        self.model.fields.logical_type
    }
    fn readable(&self) -> bool {
        self.model.fields.readable
    }
    fn writable(&self) -> bool {
        self.model.fields.writable
    }
}

#[derive(Debug)]
pub(super) struct NativeAction {
    pub(super) model: NativeModel<Action>,
    inputs: Buffer<Arc<dyn RuntimeParameter>>,
    _arc: ByteLease,
}

impl NativeAction {
    pub(super) fn new(
        original: &ByteBudget,
        raw: Shared<NativeObject>,
        projected: Shared<DriverProperties>,
    ) -> NGResult<Arc<Self>> {
        let _arc = reserve_arc::<Self>(original)?;
        let model = NativeModel::new(raw, projected, |view| match view {
            Properties::Action(value) => Some(value),
            _ => None,
        })?;
        let count = model.fields.inputs.len();
        let mut inputs = Buffer::try_with_capacity(original, count)?;
        for index in 0..count {
            let _arc = reserve_arc::<NativeParameter>(original)?;
            let fields = model
                .fields
                .clone()
                .try_map(|owner| owner.inputs.get(index).ok_or_else(wrong_role))?;
            let transform = Transform::from(&fields.transform);
            inputs.try_push_with(|| {
                Arc::new(NativeParameter {
                    fields,
                    transform,
                    _arc,
                }) as Arc<dyn RuntimeParameter>
            })?;
        }
        Ok(Arc::new(Self {
            model,
            inputs,
            _arc,
        }))
    }
}

impl RuntimeAction for NativeAction {
    fn target(&self) -> &ActionTarget {
        &self.model.fields.target
    }

    fn id(&self) -> i32 {
        self.model.fields.id
    }
    fn name(&self) -> &str {
        &self.model.fields.name
    }
    fn device_id(&self) -> i32 {
        self.model.fields.device_id
    }
    fn command(&self) -> &str {
        &self.model.fields.command
    }
    fn input_parameters(&self) -> &[Arc<dyn RuntimeParameter>] {
        &self.inputs
    }
}

#[derive(Debug)]
struct NativeParameter {
    fields: Shared<Parameter>,
    transform: Transform,
    _arc: ByteLease,
}

impl RuntimeParameter for NativeParameter {
    fn name(&self) -> &str {
        &self.fields.name
    }
    fn key(&self) -> &str {
        &self.fields.key
    }
    fn data_type(&self) -> DataType {
        self.fields.data_type
    }
    fn required(&self) -> bool {
        self.fields.required
    }
    fn default_value(&self) -> Option<&Value> {
        match &self.fields.default_value {
            ParameterDefault::Absent => None,
            ParameterDefault::Present(value) => Some(value),
        }
    }
    fn max_value(&self) -> Option<NumericBound> {
        self.fields.bounds.maximum
    }
    fn min_value(&self) -> Option<NumericBound> {
        self.fields.bounds.minimum
    }
    fn transform(&self) -> &Transform {
        &self.transform
    }
    fn wire_data_type(&self) -> DataType {
        self.fields.wire_type
    }
    fn logical_data_type(&self) -> DataType {
        self.fields.logical_type
    }
}

fn reserve_arc<T>(original: &ByteBudget) -> StdResult<ByteLease> {
    let (layout, _) = Layout::new::<[usize; 2]>()
        .extend(Layout::new::<T>())
        .map_err(|_| StdErrorKind::InvalidInput)?;
    original
        .reserve(layout.pad_to_align().size())
        .ok_or_else(|| StdErrorKind::OutOfMemory.into())
}

fn wrong_role() -> NGError {
    NGError::ConfigurationError("driver properties have another model role".into())
}

/// Convert and observe one actual driver model while its issuing factory stays installed.
pub(super) fn convert(
    factory: &NativeFactory,
    original: &ByteBudget,
    model: DriverConfiguration<'_>,
) -> NGResult<(Shared<NativeObject>, Shared<DriverProperties>)> {
    let receipt = factory
        .convert_driver_model(model)
        .map_err(|error| conversion_error("native conversion", original, error))?;
    if receipt.detail_admission_failed {
        return Err(conversion_error(
            "conversion detail",
            original,
            FactoryError::Status(NG_STATUS_RESOURCE_LIMIT),
        ));
    }
    if receipt.status != NG_STATUS_OK {
        if let Some(detail) = receipt
            .detail
            .as_deref()
            .and_then(|bytes| std_str::from_utf8(bytes).ok())
        {
            return Err(NGError::DriverError(detail.into()));
        }
        return Err(conversion_error(
            "model construction",
            original,
            FactoryError::Status(receipt.status),
        ));
    }
    let identity = receipt.driver_identity.ok_or_else(wrong_role)?;
    let raw = receipt.object.ok_or_else(wrong_role)?;
    let properties = factory
        .driver_properties(&raw, identity, original.limit())
        .map_err(|error| conversion_error("property receive", original, error))?;
    Ok((raw, properties))
}

fn conversion_error(stage: &'static str, original: &ByteBudget, error: FactoryError) -> NGError {
    if matches!(error, FactoryError::Status(NG_STATUS_RESOURCE_LIMIT))
        || matches!(&error, FactoryError::Io(cause) if cause.kind() == StdErrorKind::OutOfMemory)
    {
        tracing::warn!(
            stage,
            used_bytes = original.used_bytes(),
            limit_bytes = original.limit(),
            "Native topology allocation refused"
        );
        return EngineeringError::Capacity("native_model_bytes").into();
    }
    factory_error(error)
}

pub(super) fn factory_error(error: FactoryError) -> NGError {
    match error {
        FactoryError::Io(error) => error.into(),
        FactoryError::Status(NG_STATUS_RESOURCE_LIMIT) => {
            IoError::from(StdErrorKind::OutOfMemory).into()
        }
        FactoryError::Status(NG_STATUS_RESOURCE_RETIRED) => NGError::ServiceUnavailable,
        error => NGError::DriverError(error.to_string()),
    }
}
