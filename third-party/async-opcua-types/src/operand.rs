// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Implementation of content filters.
//!
//! These are used as part of the `Query` service, and for events.

use std::convert::TryFrom;

use crate::extension_object::{body::ExtensionBody, ExtensionObject};
use crate::{
    status_code::StatusCode, AttributeOperand, DataTypeId, ElementOperand, LiteralOperand,
    MethodId, NodeId, ObjectId, ObjectTypeId, ReferenceTypeId, SimpleAttributeOperand, VariableId,
    VariableTypeId, Variant,
};

#[derive(PartialEq)]
/// Type of operand.
pub enum OperandType {
    /// Operand pointing at another filter element.
    ElementOperand,
    /// Operand resolving to a literal value.
    LiteralOperand,
    /// Operand resolving to an attribute of some node.
    AttributeOperand,
    /// Operand resolving to an attribute of some type.
    SimpleAttributeOperand,
}

#[derive(Debug, Clone)]
/// A filter operand.
pub enum Operand {
    /// Operand pointing at another filter element.
    ElementOperand(ExtensionBody<ElementOperand>),
    /// Operand resolving to a literal value.
    LiteralOperand(ExtensionBody<LiteralOperand>),
    /// Operand resolving to an attribute of some node.
    AttributeOperand(ExtensionBody<AttributeOperand>),
    /// Operand resolving to an attribute of some type.
    SimpleAttributeOperand(ExtensionBody<SimpleAttributeOperand>),
}

impl From<i8> for LiteralOperand {
    fn from(v: i8) -> Self {
        Self::from(Variant::from(v))
    }
}

impl From<u8> for LiteralOperand {
    fn from(v: u8) -> Self {
        Self::from(Variant::from(v))
    }
}

impl From<i16> for LiteralOperand {
    fn from(v: i16) -> Self {
        Self::from(Variant::from(v))
    }
}

impl From<u16> for LiteralOperand {
    fn from(v: u16) -> Self {
        Self::from(Variant::from(v))
    }
}

impl From<i32> for LiteralOperand {
    fn from(v: i32) -> Self {
        Self::from(Variant::from(v))
    }
}

impl From<u32> for LiteralOperand {
    fn from(v: u32) -> Self {
        Self::from(Variant::from(v))
    }
}

impl From<f32> for LiteralOperand {
    fn from(v: f32) -> Self {
        Self::from(Variant::from(v))
    }
}

impl From<f64> for LiteralOperand {
    fn from(v: f64) -> Self {
        Self::from(Variant::from(v))
    }
}

impl From<bool> for LiteralOperand {
    fn from(v: bool) -> Self {
        Self::from(Variant::from(v))
    }
}

impl From<&str> for LiteralOperand {
    fn from(v: &str) -> Self {
        Self::from(Variant::from(v))
    }
}

impl From<NodeId> for LiteralOperand {
    fn from(v: NodeId) -> Self {
        Self::from(Variant::from(v))
    }
}

impl From<ObjectId> for LiteralOperand {
    fn from(v: ObjectId) -> Self {
        Self::from(Variant::NodeId(Box::new(v.into())))
    }
}

impl From<VariableId> for LiteralOperand {
    fn from(v: VariableId) -> Self {
        Self::from(Variant::NodeId(Box::new(v.into())))
    }
}

impl From<MethodId> for LiteralOperand {
    fn from(v: MethodId) -> Self {
        Self::from(Variant::NodeId(Box::new(v.into())))
    }
}

impl From<DataTypeId> for LiteralOperand {
    fn from(v: DataTypeId) -> Self {
        Self::from(Variant::NodeId(Box::new(v.into())))
    }
}

impl From<ObjectTypeId> for LiteralOperand {
    fn from(v: ObjectTypeId) -> Self {
        Self::from(Variant::NodeId(Box::new(v.into())))
    }
}

impl From<VariableTypeId> for LiteralOperand {
    fn from(v: VariableTypeId) -> Self {
        Self::from(Variant::NodeId(Box::new(v.into())))
    }
}

impl From<ReferenceTypeId> for LiteralOperand {
    fn from(v: ReferenceTypeId) -> Self {
        Self::from(Variant::NodeId(Box::new(v.into())))
    }
}

impl From<()> for LiteralOperand {
    fn from(_v: ()) -> Self {
        Self::from(Variant::from(()))
    }
}

impl From<Variant> for LiteralOperand {
    fn from(v: Variant) -> Self {
        LiteralOperand { value: v }
    }
}

impl TryFrom<ExtensionObject> for Operand {
    type Error = StatusCode;

    fn try_from(object: ExtensionObject) -> Result<Self, Self::Error> {
        if object.inner_is::<ElementOperand>() {
            return ExtensionBody::try_from(object)
                .map(Self::ElementOperand)
                .map_err(|_| StatusCode::BadFilterOperandInvalid);
        }
        if object.inner_is::<LiteralOperand>() {
            return ExtensionBody::try_from(object)
                .map(Self::LiteralOperand)
                .map_err(|_| StatusCode::BadFilterOperandInvalid);
        }
        if object.inner_is::<AttributeOperand>() {
            return ExtensionBody::try_from(object)
                .map(Self::AttributeOperand)
                .map_err(|_| StatusCode::BadFilterOperandInvalid);
        }
        if object.inner_is::<SimpleAttributeOperand>() {
            return ExtensionBody::try_from(object)
                .map(Self::SimpleAttributeOperand)
                .map_err(|_| StatusCode::BadFilterOperandInvalid);
        }
        Err(StatusCode::BadFilterOperandInvalid)
    }
}

impl From<Operand> for ExtensionObject {
    fn from(value: Operand) -> Self {
        match value {
            Operand::ElementOperand(body) => body.into(),
            Operand::LiteralOperand(body) => body.into(),
            Operand::AttributeOperand(body) => body.into(),
            Operand::SimpleAttributeOperand(body) => body.into(),
        }
    }
}

impl From<&Operand> for ExtensionObject {
    fn from(value: &Operand) -> Self {
        value.clone().into()
    }
}

impl From<ExtensionBody<ElementOperand>> for Operand {
    fn from(value: ExtensionBody<ElementOperand>) -> Self {
        Self::ElementOperand(value)
    }
}

impl From<ExtensionBody<LiteralOperand>> for Operand {
    fn from(value: ExtensionBody<LiteralOperand>) -> Self {
        Self::LiteralOperand(value)
    }
}

impl From<ExtensionBody<AttributeOperand>> for Operand {
    fn from(value: ExtensionBody<AttributeOperand>) -> Self {
        Self::AttributeOperand(value)
    }
}

impl From<ExtensionBody<SimpleAttributeOperand>> for Operand {
    fn from(value: ExtensionBody<SimpleAttributeOperand>) -> Self {
        Self::SimpleAttributeOperand(value)
    }
}

impl Operand {
    /// Get the operand type.
    pub fn operand_type(&self) -> OperandType {
        match self {
            Operand::ElementOperand(_) => OperandType::ElementOperand,
            Operand::LiteralOperand(_) => OperandType::LiteralOperand,
            Operand::AttributeOperand(_) => OperandType::AttributeOperand,
            Operand::SimpleAttributeOperand(_) => OperandType::SimpleAttributeOperand,
        }
    }

    /// Return `true` if the operand is an element operand.
    pub fn is_element(&self) -> bool {
        self.operand_type() == OperandType::ElementOperand
    }

    /// Return `true` if the operand is a literal operand.
    pub fn is_literal(&self) -> bool {
        self.operand_type() == OperandType::LiteralOperand
    }

    /// Return `true` if the operand is an attribute operand.
    pub fn is_attribute(&self) -> bool {
        self.operand_type() == OperandType::AttributeOperand
    }

    /// Return `true` if the operand is a simple attribute operand.
    pub fn is_simple_attribute(&self) -> bool {
        self.operand_type() == OperandType::SimpleAttributeOperand
    }
}
