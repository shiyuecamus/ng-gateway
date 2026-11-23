// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Contains the implementation of `ObjectType` and `ObjectTypeBuilder`.

use opcua_types::numeric_range::NumericRange;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    EncodingResult, Error,
};
use opcua_types::{AttributeId, DataEncoding, DataValue, StatusCode, TimestampsToReturn, Variant};

use super::{base::Base, node::Node, node::NodeBase};

node_builder_impl!(ObjectTypeBuilder, ObjectType);

node_builder_impl_generates_event!(ObjectTypeBuilder);
node_builder_impl_subtype!(ObjectTypeBuilder);
node_builder_impl_component_of!(ObjectTypeBuilder);
node_builder_impl_property_of!(ObjectTypeBuilder);

impl ObjectTypeBuilder {
    /// Set whether the object type is abstract, meaning
    /// it cannot be used by types in the instance hierarchy.
    pub fn is_abstract(mut self, is_abstract: bool) -> Self {
        self.node.set_is_abstract(is_abstract);
        self
    }

    /// Set the object type write mask.
    pub fn write_mask(mut self, write_mask: WriteMask) -> Self {
        self.node.set_write_mask(write_mask);
        self
    }
}

/// A concrete ObjectType retains guarded common properties and fixed-size class state.
#[derive(Debug)]
pub struct ObjectType {
    pub(super) base: Base,
    pub(super) is_abstract: bool,
}

node_base_impl!(ObjectType);

impl ObjectType {
    /// Validate the concrete class before it can become an admitted node.
    pub fn new(base: Base, is_abstract: bool) -> EncodingResult<Self> {
        if base.node_class() != NodeClass::ObjectType {
            return Err(Error::new(
                StatusCode::BadNodeClassInvalid,
                "Common properties have a different concrete node class",
            ));
        }
        Ok(Self { base, is_abstract })
    }

    /// Check the complete node before publication.
    pub fn is_valid(&self) -> bool {
        self.base.is_valid() && self.base.node_class() == NodeClass::ObjectType
    }

    /// Read the fixed-size is abstract property.
    pub fn is_abstract(&self) -> bool {
        self.is_abstract
    }

    /// Update the fixed-size is abstract property.
    pub fn set_is_abstract(&mut self, value: bool) {
        self.is_abstract = value;
    }
}

impl TryFrom<Base> for ObjectType {
    type Error = Error;
    fn try_from(base: Base) -> EncodingResult<Self> {
        Self::new(base, false)
    }
}

impl Node for ObjectType {
    fn get_attribute_max_age(
        &self,
        timestamps_to_return: TimestampsToReturn,
        attribute_id: AttributeId,
        index_range: &NumericRange,
        data_encoding: &DataEncoding,
        max_age: f64,
    ) -> EncodingResult<Option<Decoded<DataValue>>> {
        match attribute_id {
            AttributeId::IsAbstract => {
                let value: Decoded<Variant> = DecodeScope::new(self.allocation_budget())
                    .finish(self.is_abstract)
                    .into();
                Ok(Some(value.into()))
            }
            _ => self.base.get_attribute_max_age(
                timestamps_to_return,
                attribute_id,
                index_range,
                data_encoding,
                max_age,
            ),
        }
    }

    fn set_attribute(
        &mut self,
        attribute_id: AttributeId,
        value: &Variant,
    ) -> Result<(), StatusCode> {
        match (attribute_id, value) {
            (AttributeId::IsAbstract, Variant::Boolean(value)) => {
                self.is_abstract = *value;
                Ok(())
            }
            (AttributeId::IsAbstract, _) => Err(StatusCode::BadTypeMismatch),
            _ => self.base.set_attribute(attribute_id, value),
        }
    }
}
