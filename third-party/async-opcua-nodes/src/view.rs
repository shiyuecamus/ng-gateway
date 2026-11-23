// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Contains the implementation of `View` and `ViewBuilder`.
use opcua_types::numeric_range::NumericRange;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    EncodingResult, Error,
};
use opcua_types::{AttributeId, DataEncoding, DataValue, StatusCode, TimestampsToReturn, Variant};

use super::{base::Base, node::Node, node::NodeBase, EventNotifier};

node_builder_impl!(ViewBuilder, View);

node_builder_impl_generates_event!(ViewBuilder);

impl ViewBuilder {
    /// Set whether the view contains no loops.
    pub fn contains_no_loops(mut self, contains_no_loops: bool) -> Self {
        self.node.set_contains_no_loops(contains_no_loops);
        self
    }

    /// Set view event notifier.
    pub fn event_notifier(mut self, event_notifier: EventNotifier) -> Self {
        self.node.set_event_notifier(event_notifier);
        self
    }

    /// Set view write mask.
    pub fn write_mask(mut self, write_mask: WriteMask) -> Self {
        self.node.set_write_mask(write_mask);
        self
    }
}

/// A concrete View retains guarded common properties and fixed-size class state.
#[derive(Debug)]
pub struct View {
    pub(super) base: Base,
    pub(super) event_notifier: EventNotifier,
    pub(super) contains_no_loops: bool,
}

node_base_impl!(View);

impl View {
    /// Validate the concrete class before it can become an admitted node.
    pub fn new(
        base: Base,
        event_notifier: EventNotifier,
        contains_no_loops: bool,
    ) -> EncodingResult<Self> {
        if base.node_class() != NodeClass::View {
            return Err(Error::new(
                StatusCode::BadNodeClassInvalid,
                "Common properties have a different concrete node class",
            ));
        }
        Ok(Self {
            base,
            event_notifier,
            contains_no_loops,
        })
    }

    /// Check the complete node before publication.
    pub fn is_valid(&self) -> bool {
        self.base.is_valid() && self.base.node_class() == NodeClass::View
    }

    /// Read the fixed-size event notifier property.
    pub fn event_notifier(&self) -> EventNotifier {
        self.event_notifier
    }

    /// Update the fixed-size event notifier property.
    pub fn set_event_notifier(&mut self, value: EventNotifier) {
        self.event_notifier = value;
    }

    /// Read the fixed-size contains no loops property.
    pub fn contains_no_loops(&self) -> bool {
        self.contains_no_loops
    }

    /// Update the fixed-size contains no loops property.
    pub fn set_contains_no_loops(&mut self, value: bool) {
        self.contains_no_loops = value;
    }
}

impl TryFrom<Base> for View {
    type Error = Error;
    fn try_from(base: Base) -> EncodingResult<Self> {
        Self::new(base, EventNotifier::empty(), true)
    }
}

impl Node for View {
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
            AttributeId::ContainsNoLoops => {
                let value: Decoded<Variant> = DecodeScope::new(self.allocation_budget())
                    .finish(self.contains_no_loops)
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
            (AttributeId::ContainsNoLoops, Variant::Boolean(value)) => {
                self.contains_no_loops = *value;
                Ok(())
            }
            (AttributeId::ContainsNoLoops, _) => Err(StatusCode::BadTypeMismatch),
            _ => self.base.set_attribute(attribute_id, value),
        }
    }
}
