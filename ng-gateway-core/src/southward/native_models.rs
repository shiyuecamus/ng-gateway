//! Host-local views of the opaque models that a native driver actually converted.

use ng_gateway_domain::error::{NGError, NGResult};
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_native::{
    driver_properties::{DriverProperties, Properties},
    factory::{DriverConfiguration, FactoryError, NativeFactory},
    operation::NativeObject,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::{Buffer, Shared},
};
#[cfg(test)]
use ng_gateway_sdk::southward::RuntimeChannel;
use ng_gateway_sdk::{
    ffi::abi::{NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED},
    ffi::driver_properties::{self as properties, ParameterDefault},
    southward::{
        model::ConnectionPolicy,
        types::{AccessMode, DataPointType, ReportType, Status},
        RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    transform::Transform,
};
use std::{alloc::Layout, io, sync::Arc};

#[derive(Debug)]
pub(super) struct NativeModel<T: 'static> {
    pub(super) raw: Shared<NativeObject>,
    fields: Shared<T>,
}

impl<T: 'static> NativeModel<T> {
    fn new(
        original: &ByteBudget,
        raw: Shared<NativeObject>,
        projected: DriverProperties,
        select: impl for<'a> FnOnce(&'a Properties) -> Option<&'a T>,
    ) -> NGResult<Self> {
        let fields = Shared::try_new(original, || projected)?
            .try_map(|owner| select(owner.value()).ok_or_else(wrong_role))?;
        Ok(Self { raw, fields })
    }
}

/// Channel metadata used by Core. Protocol configuration stays in the issuing image.
#[derive(Debug)]
enum ChannelOwner {
    Native(NativeModel<properties::Channel>),
    #[cfg(test)]
    Linked(Arc<dyn RuntimeChannel>),
}

#[derive(Debug)]
pub(crate) struct RuntimeChannelView {
    owner: ChannelOwner,
    _arc: Option<ByteLease>,
}

impl RuntimeChannelView {
    pub(super) fn native(
        original: &ByteBudget,
        raw: Shared<NativeObject>,
        projected: DriverProperties,
    ) -> NGResult<Arc<Self>> {
        let credit = reserve_arc::<Self>(original)?;
        let model = NativeModel::new(original, raw, projected, |view| match view {
            Properties::Channel(value) => Some(value),
            _ => None,
        })?;
        Ok(Arc::new(Self {
            owner: ChannelOwner::Native(model),
            _arc: Some(credit),
        }))
    }

    #[cfg(test)]
    pub(crate) fn from_linked(channel: Arc<dyn RuntimeChannel>) -> Arc<Self> {
        Arc::new(Self {
            owner: ChannelOwner::Linked(channel),
            _arc: None,
        })
    }

    pub(super) fn raw(&self) -> NGResult<&Shared<NativeObject>> {
        match &self.owner {
            ChannelOwner::Native(native) => Ok(&native.raw),
            #[cfg(test)]
            ChannelOwner::Linked(_) => Err(wrong_role()),
        }
    }

    #[cfg(test)]
    pub(super) fn linked(&self) -> NGResult<&Arc<dyn RuntimeChannel>> {
        match &self.owner {
            ChannelOwner::Linked(linked) => Ok(linked),
            ChannelOwner::Native(_) => Err(wrong_role()),
        }
    }

    pub fn id(&self) -> i32 {
        match &self.owner {
            ChannelOwner::Native(model) => model.fields.id,
            #[cfg(test)]
            ChannelOwner::Linked(model) => model.id(),
        }
    }

    pub fn name(&self) -> &str {
        match &self.owner {
            ChannelOwner::Native(model) => &model.fields.name,
            #[cfg(test)]
            ChannelOwner::Linked(model) => model.name(),
        }
    }

    pub fn driver_id(&self) -> i32 {
        match &self.owner {
            ChannelOwner::Native(model) => model.fields.driver_id,
            #[cfg(test)]
            ChannelOwner::Linked(model) => model.driver_id(),
        }
    }

    pub fn report_type(&self) -> ReportType {
        match &self.owner {
            ChannelOwner::Native(model) => model.fields.report_type,
            #[cfg(test)]
            ChannelOwner::Linked(model) => model.report_type(),
        }
    }

    pub fn period(&self) -> Option<u32> {
        match &self.owner {
            ChannelOwner::Native(model) => model.fields.period,
            #[cfg(test)]
            ChannelOwner::Linked(model) => model.period(),
        }
    }

    pub fn status(&self) -> Status {
        match &self.owner {
            ChannelOwner::Native(model) => model.fields.status,
            #[cfg(test)]
            ChannelOwner::Linked(model) => model.status(),
        }
    }

    pub fn connection_policy(&self) -> &ConnectionPolicy {
        match &self.owner {
            ChannelOwner::Native(model) => &model.fields.connection_policy,
            #[cfg(test)]
            ChannelOwner::Linked(model) => model.connection_policy(),
        }
    }

    pub fn collectable(&self) -> bool {
        match &self.owner {
            ChannelOwner::Native(model) => model.fields.collectable,
            #[cfg(test)]
            ChannelOwner::Linked(model) => model.collectable(),
        }
    }
}

#[derive(Debug)]
pub(super) struct NativeDevice {
    pub(super) model: NativeModel<properties::Device>,
    _arc: ByteLease,
}

impl NativeDevice {
    pub(super) fn new(
        original: &ByteBudget,
        raw: Shared<NativeObject>,
        projected: DriverProperties,
    ) -> NGResult<Arc<Self>> {
        let _arc = reserve_arc::<Self>(original)?;
        let model = NativeModel::new(original, raw, projected, |view| match view {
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
    pub(super) model: NativeModel<properties::Point>,
    transform: Transform,
    _arc: ByteLease,
}

impl NativePoint {
    pub(super) fn new(
        original: &ByteBudget,
        raw: Shared<NativeObject>,
        projected: DriverProperties,
    ) -> NGResult<Arc<Self>> {
        let _arc = reserve_arc::<Self>(original)?;
        let model = NativeModel::new(original, raw, projected, |view| match view {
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
    fn data_type(&self) -> DataType {
        self.model.fields.data_type
    }
    fn access_mode(&self) -> AccessMode {
        self.model.fields.access_mode
    }
    fn unit(&self) -> Option<&str> {
        self.model.fields.unit.as_deref()
    }
    fn min_value(&self) -> Option<f64> {
        self.model.fields.bounds.minimum.map(f64::from_bits)
    }
    fn max_value(&self) -> Option<f64> {
        self.model.fields.bounds.maximum.map(f64::from_bits)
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
    pub(super) model: NativeModel<properties::Action>,
    inputs: Buffer<Arc<dyn RuntimeParameter>>,
    _arc: ByteLease,
}

impl NativeAction {
    pub(super) fn new(
        original: &ByteBudget,
        raw: Shared<NativeObject>,
        projected: DriverProperties,
    ) -> NGResult<Arc<Self>> {
        let _arc = reserve_arc::<Self>(original)?;
        let model = NativeModel::new(original, raw, projected, |view| match view {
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
    fields: Shared<properties::Parameter>,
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
    fn default_value(&self) -> Option<&serde_json::Value> {
        match &self.fields.default_value {
            ParameterDefault::Absent => None,
            ParameterDefault::Present(value) => Some(value),
        }
    }
    fn max_value(&self) -> Option<f64> {
        self.fields.bounds.maximum.map(f64::from_bits)
    }
    fn min_value(&self) -> Option<f64> {
        self.fields.bounds.minimum.map(f64::from_bits)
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

fn reserve_arc<T>(original: &ByteBudget) -> io::Result<ByteLease> {
    let (layout, _) = Layout::new::<[usize; 2]>()
        .extend(Layout::new::<T>())
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    original
        .reserve(layout.pad_to_align().size())
        .ok_or_else(|| io::ErrorKind::OutOfMemory.into())
}

fn wrong_role() -> NGError {
    NGError::ConfigurationError("driver properties have another model role".into())
}

/// Convert and observe one actual driver model while its issuing factory stays installed.
pub(super) fn convert(
    factory: &NativeFactory,
    original: &ByteBudget,
    model: DriverConfiguration<'_>,
) -> NGResult<(Shared<NativeObject>, DriverProperties)> {
    let receipt = factory.convert_driver_model(model).map_err(|error| {
        #[cfg(feature = "phase01-observation")]
        observe_conversion_refusal("native conversion", original, &error);
        factory_error(error)
    })?;
    if receipt.detail_admission_failed {
        return Err(io::Error::from(io::ErrorKind::OutOfMemory).into());
    }
    if receipt.status != NG_STATUS_OK {
        if let Some(detail) = receipt
            .detail
            .as_deref()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
        {
            return Err(NGError::DriverError(detail.into()));
        }
        return Err(factory_error(FactoryError::Status(receipt.status)));
    }
    let identity = receipt.driver_identity.ok_or_else(wrong_role)?;
    let raw = receipt.object.ok_or_else(wrong_role)?;
    let properties = factory
        .driver_properties(&raw, identity, original.limit())
        .map_err(|error| {
            #[cfg(feature = "phase01-observation")]
            observe_conversion_refusal("property receive", original, &error);
            factory_error(error)
        })?;
    Ok((raw, properties))
}

#[cfg(feature = "phase01-observation")]
fn observe_conversion_refusal(stage: &'static str, original: &ByteBudget, error: &FactoryError) {
    if matches!(error, FactoryError::Status(NG_STATUS_RESOURCE_LIMIT))
        || matches!(error, FactoryError::Io(error) if error.kind() == io::ErrorKind::OutOfMemory)
    {
        tracing::warn!(
            stage,
            used_bytes = original.used_bytes(),
            limit_bytes = original.limit(),
            "Native topology allocation refused"
        );
    }
}

pub(super) fn factory_error(error: FactoryError) -> NGError {
    match error {
        FactoryError::Io(error) => error.into(),
        FactoryError::Status(NG_STATUS_RESOURCE_LIMIT) => {
            io::Error::from(io::ErrorKind::OutOfMemory).into()
        }
        FactoryError::Status(NG_STATUS_RESOURCE_RETIRED) => NGError::ServiceUnavailable,
        error => NGError::DriverError(error.to_string()),
    }
}
