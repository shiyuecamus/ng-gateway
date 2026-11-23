//! AddNodes attribute views retain original admitted bodies across dispatch and replies.

use crate::{
    extension_object::{body::ExtensionBody, ExtensionObject},
    status_code::StatusCode,
    DataTypeAttributes, GenericAttributes, MethodAttributes, ObjectAttributes,
    ObjectTypeAttributes, ReferenceTypeAttributes, VariableAttributes, VariableTypeAttributes,
    ViewAttributes,
};

/// A validated attribute collection shares its original backing without a deep clone.
#[derive(Clone, Debug)]
pub enum AddNodeAttributes {
    /// Original admitted ObjectAttributes body.
    Object(ExtensionBody<ObjectAttributes>),
    /// Original admitted VariableAttributes body.
    Variable(ExtensionBody<VariableAttributes>),
    /// Original admitted MethodAttributes body.
    Method(ExtensionBody<MethodAttributes>),
    /// Original admitted ObjectTypeAttributes body.
    ObjectType(ExtensionBody<ObjectTypeAttributes>),
    /// Original admitted VariableTypeAttributes body.
    VariableType(ExtensionBody<VariableTypeAttributes>),
    /// Original admitted ReferenceTypeAttributes body.
    ReferenceType(ExtensionBody<ReferenceTypeAttributes>),
    /// Original admitted DataTypeAttributes body.
    DataType(ExtensionBody<DataTypeAttributes>),
    /// Original admitted ViewAttributes body.
    View(ExtensionBody<ViewAttributes>),
    /// Original admitted GenericAttributes body.
    Generic(ExtensionBody<GenericAttributes>),
    /// No extra attributes or allocation.
    None,
}

impl TryFrom<ExtensionObject> for AddNodeAttributes {
    type Error = StatusCode;

    fn try_from(object: ExtensionObject) -> Result<Self, Self::Error> {
        if object.is_null() {
            return Ok(Self::None);
        }
        if object.inner_is::<ObjectAttributes>() {
            return ExtensionBody::try_from(object)
                .map(Self::Object)
                .map_err(|_| StatusCode::BadNodeAttributesInvalid);
        }
        if object.inner_is::<VariableAttributes>() {
            return ExtensionBody::try_from(object)
                .map(Self::Variable)
                .map_err(|_| StatusCode::BadNodeAttributesInvalid);
        }
        if object.inner_is::<MethodAttributes>() {
            return ExtensionBody::try_from(object)
                .map(Self::Method)
                .map_err(|_| StatusCode::BadNodeAttributesInvalid);
        }
        if object.inner_is::<ObjectTypeAttributes>() {
            return ExtensionBody::try_from(object)
                .map(Self::ObjectType)
                .map_err(|_| StatusCode::BadNodeAttributesInvalid);
        }
        if object.inner_is::<VariableTypeAttributes>() {
            return ExtensionBody::try_from(object)
                .map(Self::VariableType)
                .map_err(|_| StatusCode::BadNodeAttributesInvalid);
        }
        if object.inner_is::<ReferenceTypeAttributes>() {
            return ExtensionBody::try_from(object)
                .map(Self::ReferenceType)
                .map_err(|_| StatusCode::BadNodeAttributesInvalid);
        }
        if object.inner_is::<DataTypeAttributes>() {
            return ExtensionBody::try_from(object)
                .map(Self::DataType)
                .map_err(|_| StatusCode::BadNodeAttributesInvalid);
        }
        if object.inner_is::<ViewAttributes>() {
            return ExtensionBody::try_from(object)
                .map(Self::View)
                .map_err(|_| StatusCode::BadNodeAttributesInvalid);
        }
        if object.inner_is::<GenericAttributes>() {
            return ExtensionBody::try_from(object)
                .map(Self::Generic)
                .map_err(|_| StatusCode::BadNodeAttributesInvalid);
        }
        Err(StatusCode::BadNodeAttributesInvalid)
    }
}

impl From<AddNodeAttributes> for ExtensionObject {
    fn from(value: AddNodeAttributes) -> Self {
        match value {
            AddNodeAttributes::Object(value) => value.into(),
            AddNodeAttributes::Variable(value) => value.into(),
            AddNodeAttributes::Method(value) => value.into(),
            AddNodeAttributes::ObjectType(value) => value.into(),
            AddNodeAttributes::VariableType(value) => value.into(),
            AddNodeAttributes::ReferenceType(value) => value.into(),
            AddNodeAttributes::DataType(value) => value.into(),
            AddNodeAttributes::View(value) => value.into(),
            AddNodeAttributes::Generic(value) => value.into(),
            AddNodeAttributes::None => Self::null(),
        }
    }
}

impl From<&AddNodeAttributes> for ExtensionObject {
    fn from(value: &AddNodeAttributes) -> Self {
        value.clone().into()
    }
}
