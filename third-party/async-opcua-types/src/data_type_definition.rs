//! Typed data-type definitions retain their original admitted dynamic body.

use crate::{
    extension_object::{body::ExtensionBody, ExtensionObject},
    EnumDefinition, StatusCode, StructureDefinition, Variant,
};

/// An immutable definition view keeps its original allocation through resident and reply owners.
#[derive(Debug, Clone)]
pub enum DataTypeDefinition {
    /// Structure definition and its original Box admission.
    Structure(ExtensionBody<StructureDefinition>),
    /// Enum definition and its original Box admission.
    Enum(ExtensionBody<EnumDefinition>),
}

impl From<ExtensionBody<StructureDefinition>> for DataTypeDefinition {
    fn from(value: ExtensionBody<StructureDefinition>) -> Self {
        Self::Structure(value)
    }
}

impl From<ExtensionBody<EnumDefinition>> for DataTypeDefinition {
    fn from(value: ExtensionBody<EnumDefinition>) -> Self {
        Self::Enum(value)
    }
}

impl TryFrom<ExtensionObject> for DataTypeDefinition {
    type Error = StatusCode;

    fn try_from(object: ExtensionObject) -> Result<Self, Self::Error> {
        if object.inner_is::<StructureDefinition>() {
            ExtensionBody::try_from(object)
                .map(Self::Structure)
                .map_err(|_| StatusCode::BadDataTypeIdUnknown)
        } else if object.inner_is::<EnumDefinition>() {
            ExtensionBody::try_from(object)
                .map(Self::Enum)
                .map_err(|_| StatusCode::BadDataTypeIdUnknown)
        } else {
            Err(StatusCode::BadDataTypeIdUnknown)
        }
    }
}

impl From<DataTypeDefinition> for ExtensionObject {
    fn from(value: DataTypeDefinition) -> Self {
        match value {
            DataTypeDefinition::Structure(value) => value.into(),
            DataTypeDefinition::Enum(value) => value.into(),
        }
    }
}

impl From<DataTypeDefinition> for Variant {
    fn from(value: DataTypeDefinition) -> Self {
        ExtensionObject::from(value).into()
    }
}
