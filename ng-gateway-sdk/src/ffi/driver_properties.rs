//! Common model properties observed from the exact converted southward object.

use super::{
    abi::{
        NgByteSlice, NgDriverPropertiesReceiver, NgDriverPropertiesView, NgFactoryHandle,
        NgNativeObject, NG_STATUS_INVALID_BUFFER, NG_STATUS_PLUGIN_FAILURE,
        NG_STATUS_RESOURCE_LIMIT,
    },
    factory::Factory,
    object::{self, DriverModel},
    owned, wire,
};
use crate::{
    allocation::Shared,
    southward::{
        model::ConnectionPolicy,
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        DriverFactory, RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter,
        RuntimePoint,
    },
    transform::Transform,
};

use ng_gateway_models::{
    control::method::ActionTarget,
    key::SnapshotScope,
    sample::FeedbackBasis,
    value::{data_type::DataType, range::NumericBound},
};
use serde::{ser::SerializeSeq, Deserialize, Serialize, Serializer};
use serde_json::Value;
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    sync::Arc,
};

/// Observe only the common fields of one exact model while it stays in the issuing image.
///
/// # Safety
/// The host retains this factory, the exact converted model, and its exclusive receiver.
pub unsafe extern "C" fn project(
    handle: NgFactoryHandle,
    raw: NgNativeObject,
    maximum: u64,
    receiver: NgDriverPropertiesReceiver,
) -> u32 {
    let Some(visit) = receiver.visit else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let Ok(maximum) = usize::try_from(maximum) else {
        return NG_STATUS_RESOURCE_LIMIT;
    };
    // SAFETY: Both issuing-image objects are exclusively installed by the original host.
    let (Some(factory), Some(model)) = (unsafe {
        (
            owned::borrow::<Factory<Shared<dyn DriverFactory>>>(handle),
            object::driver_model(raw),
        )
    }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    catch_unwind(AssertUnwindSafe(|| {
        let budget = &factory.model_budget;
        let encoded = match model {
            DriverModel::Channel(channel) => {
                wire::bounded_json(budget, maximum, &Channel::from(channel.as_ref()))
            }
            DriverModel::Device(device) => {
                wire::bounded_json(budget, maximum, &Device::from(device.as_ref()))
            }
            DriverModel::Point(point) => {
                wire::bounded_json(budget, maximum, &Point::from(point.as_ref()))
            }
            DriverModel::Action(action) => {
                wire::bounded_json(budget, maximum, &Action::from(action.as_ref()))
            }
        };
        let Ok(encoded) = encoded else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        let view = NgDriverPropertiesView {
            identity: model.identity(),
            properties: NgByteSlice {
                data: encoded.as_ptr(),
                len: encoded.len() as u64,
            },
            kind: raw.kind,
            reserved: 0,
            parameter_count: match model {
                DriverModel::Action(action) => action.input_parameters().len() as u64,
                _ => 0,
            },
        };
        // SAFETY: The complete model, immutable encoded data, and the receiver are live through return.
        unsafe { visit(receiver.context, &view) }
    }))
    .unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

/// The effective channel fields used by the gateway independently of protocol settings.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Channel<Name = String, Policy = ConnectionPolicy> {
    pub id: i32,
    pub driver_id: i32,
    pub name: Name,
    pub collection_type: CollectionType,
    pub report_type: ReportType,
    pub period: Option<u32>,
    pub status: Status,
    pub connection_policy: Policy,
    pub collectable: bool,
}

impl<'a> From<&'a dyn RuntimeChannel> for Channel<&'a str, &'a ConnectionPolicy> {
    fn from(channel: &'a dyn RuntimeChannel) -> Self {
        Self {
            id: channel.id(),
            driver_id: channel.driver_id(),
            name: channel.name(),
            collection_type: channel.collection_type(),
            report_type: channel.report_type(),
            period: channel.period(),
            status: channel.status(),
            connection_policy: channel.connection_policy(),
            collectable: channel.collectable(),
        }
    }
}

/// The effective device identity and status.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Device<Text = String> {
    pub id: i32,
    pub channel_id: i32,
    pub device_name: Text,
    pub device_type: Text,
    pub status: Status,
}

impl<'a> From<&'a dyn RuntimeDevice> for Device<&'a str> {
    fn from(device: &'a dyn RuntimeDevice) -> Self {
        Self {
            id: device.id(),
            channel_id: device.channel_id(),
            device_name: device.device_name(),
            device_type: device.device_type(),
            status: device.status(),
        }
    }
}

/// The two optional endpoints retain their declared numeric representation.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NumericBounds {
    /// Logical minimum, including exact wide integer text.
    pub minimum: Option<NumericBound>,
    /// Logical maximum.
    pub maximum: Option<NumericBound>,
}

/// Exact optional floating-point factors in the effective logical transformation.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TransformProperties {
    data_type: Option<DataType>,
    scale: Option<u64>,
    offset: Option<u64>,
    negate: bool,
}

impl From<&Transform> for TransformProperties {
    fn from(value: &Transform) -> Self {
        Self {
            data_type: value.transform_data_type,
            scale: value.transform_scale.map(f64::to_bits),
            offset: value.transform_offset.map(f64::to_bits),
            negate: value.transform_negate,
        }
    }
}

impl From<&TransformProperties> for Transform {
    fn from(value: &TransformProperties) -> Self {
        Self {
            transform_data_type: value.data_type,
            transform_scale: value.scale.map(f64::from_bits),
            transform_offset: value.offset.map(f64::from_bits),
            transform_negate: value.negate,
        }
    }
}

/// Complete common point semantics after the issuing driver's model conversion.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Point<Text = String> {
    pub id: i32,
    pub device_id: i32,
    pub name: Text,
    pub key: Text,
    pub kind: DataPointType,
    /// Immutable collection and ingress namespace declared by the issuing driver.
    pub scope: SnapshotScope,
    /// Admissible evidence for this particular converted point.
    pub feedback_basis: Option<FeedbackBasis>,
    pub data_type: DataType,
    pub wire_type: DataType,
    pub logical_type: DataType,
    pub access_mode: AccessMode,
    pub unit: Option<Text>,
    pub bounds: NumericBounds,
    pub transform: TransformProperties,
    pub readable: bool,
    pub writable: bool,
}

impl<'a> From<&'a dyn RuntimePoint> for Point<&'a str> {
    fn from(point: &'a dyn RuntimePoint) -> Self {
        Self {
            id: point.id(),
            device_id: point.device_id(),
            name: point.name(),
            key: point.key(),
            kind: point.r#type(),
            scope: point.snapshot_scope(),
            feedback_basis: point.feedback_basis(),
            data_type: point.data_type(),
            wire_type: point.wire_data_type(),
            logical_type: point.logical_data_type(),
            access_mode: point.access_mode(),
            unit: point.unit(),
            bounds: NumericBounds {
                minimum: point.min_value(),
                maximum: point.max_value(),
            },
            transform: point.transform().into(),
            readable: point.readable(),
            writable: point.writable(),
        }
    }
}

/// An explicitly configured JSON null remains a configured default.
#[derive(Debug, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "camelCase",
    deny_unknown_fields
)]
pub enum ParameterDefault<V = Value> {
    Absent,
    Present(V),
}

/// One converted action parameter, retaining its actual typed default and ordering.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Parameter<Text = String, DefaultValue = Value> {
    pub name: Text,
    pub key: Text,
    pub data_type: DataType,
    pub wire_type: DataType,
    pub logical_type: DataType,
    pub required: bool,
    pub default_value: ParameterDefault<DefaultValue>,
    pub bounds: NumericBounds,
    pub transform: TransformProperties,
}

impl<'a> From<&'a dyn RuntimeParameter> for Parameter<&'a str, &'a Value> {
    fn from(parameter: &'a dyn RuntimeParameter) -> Self {
        Self {
            name: parameter.name(),
            key: parameter.key(),
            data_type: parameter.data_type(),
            wire_type: parameter.wire_data_type(),
            logical_type: parameter.logical_data_type(),
            required: parameter.required(),
            default_value: parameter
                .default_value()
                .map_or(ParameterDefault::Absent, ParameterDefault::Present),
            bounds: NumericBounds {
                minimum: parameter.min_value(),
                maximum: parameter.max_value(),
            },
            transform: parameter.transform().into(),
        }
    }
}

/// The effective command and all of its ordered typed parameters.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Action<Text = String, Inputs = Vec<Parameter>, Target = ActionTarget> {
    pub id: i32,
    pub device_id: i32,
    pub name: Text,
    pub command: Text,
    pub inputs: Inputs,
    pub target: Target,
}

pub(super) struct BorrowedParameters<'a>(&'a [Arc<dyn RuntimeParameter>]);

impl Serialize for BorrowedParameters<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut output = serializer.serialize_seq(Some(self.0.len()))?;
        for parameter in self.0 {
            output.serialize_element(&Parameter::from(parameter.as_ref()))?;
        }
        output.end()
    }
}

impl<'a> From<&'a dyn RuntimeAction> for Action<&'a str, BorrowedParameters<'a>, &'a ActionTarget> {
    fn from(action: &'a dyn RuntimeAction) -> Self {
        Self {
            id: action.id(),
            device_id: action.device_id(),
            name: action.name(),
            command: action.command(),
            inputs: BorrowedParameters(action.input_parameters()),
            target: action.target(),
        }
    }
}
