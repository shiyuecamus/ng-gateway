// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Contains the implementation of `Object` and `ObjectBuilder`.

use opcua_types::numeric_range::NumericRange;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    EncodingResult, Error,
};
use opcua_types::{
    AttributeId, DataEncoding, DataValue, ObjectTypeId, StatusCode, TimestampsToReturn, Variant,
};

use super::{base::Base, node::Node, node::NodeBase, EventNotifier};

node_builder_impl!(ObjectBuilder, Object);
node_builder_impl_component_of!(ObjectBuilder);
node_builder_impl_property_of!(ObjectBuilder);

impl ObjectBuilder {
    /// Get whether this is building an object with `FolderType` as the
    /// type definition.
    pub fn is_folder(self) -> EncodingResult<Self> {
        self.has_type_definition(&NodeId::from(ObjectTypeId::FolderType))
    }

    /// Set the fixed-size event notifier flags.
    pub fn event_notifier(mut self, value: EventNotifier) -> Self {
        self.node.set_event_notifier(value);
        self
    }
    /// Set the fixed-size write mask.
    pub fn write_mask(mut self, value: WriteMask) -> Self {
        self.node.set_write_mask(value);
        self
    }
    /// Stage a HasTypeDefinition relationship.
    pub fn has_type_definition(self, target: &NodeId) -> EncodingResult<Self> {
        self.reference(
            target,
            ReferenceTypeId::HasTypeDefinition,
            ReferenceDirection::Forward,
        )
    }
    /// Stage a HasEventSource relationship.
    pub fn has_event_source(self, target: &NodeId) -> EncodingResult<Self> {
        self.reference(
            target,
            ReferenceTypeId::HasEventSource,
            ReferenceDirection::Forward,
        )
    }
}

/// A concrete Object retains guarded common properties and fixed-size class state.
#[derive(Debug)]
pub struct Object {
    pub(super) base: Base,
    pub(super) event_notifier: EventNotifier,
}

node_base_impl!(Object);

impl Object {
    /// Validate the concrete class before it can become an admitted node.
    pub fn new(base: Base, event_notifier: EventNotifier) -> EncodingResult<Self> {
        if base.node_class() != NodeClass::Object {
            return Err(Error::new(
                StatusCode::BadNodeClassInvalid,
                "Common properties have a different concrete node class",
            ));
        }
        Ok(Self {
            base,
            event_notifier,
        })
    }

    /// Check the complete node before publication.
    pub fn is_valid(&self) -> bool {
        self.base.is_valid() && self.base.node_class() == NodeClass::Object
    }

    /// Read the fixed-size event notifier property.
    pub fn event_notifier(&self) -> EventNotifier {
        self.event_notifier
    }

    /// Update the fixed-size event notifier property.
    pub fn set_event_notifier(&mut self, value: EventNotifier) {
        self.event_notifier = value;
    }
}

impl TryFrom<Base> for Object {
    type Error = Error;
    fn try_from(base: Base) -> EncodingResult<Self> {
        Self::new(base, EventNotifier::empty())
    }
}

impl Node for Object {
    fn get_attribute_max_age(
        &self,
        timestamps_to_return: TimestampsToReturn,
        attribute_id: AttributeId,
        index_range: &NumericRange,
        data_encoding: &DataEncoding,
        max_age: f64,
    ) -> EncodingResult<Option<Decoded<DataValue>>> {
        match attribute_id {
            AttributeId::EventNotifier => {
                let value: Decoded<Variant> = DecodeScope::new(self.allocation_budget())
                    .finish(self.event_notifier.bits())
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
            (AttributeId::EventNotifier, Variant::Byte(value)) => {
                self.event_notifier =
                    EventNotifier::from_bits(*value).ok_or(StatusCode::BadOutOfRange)?;
                Ok(())
            }
            (AttributeId::EventNotifier, _) => Err(StatusCode::BadTypeMismatch),
            _ => self.base.set_attribute(attribute_id, value),
        }
    }
}
