// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Common node properties retain each mutable backing through its actual replacement.

use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    numeric_range::NumericRange,
    AttributeId, DataEncoding, DataValue, EncodingResult, Error, LocalizedText, NodeClass, NodeId,
    QualifiedName, StatusCode, TimestampsToReturn, Variant, WriteMask,
};

use super::node::{Node, NodeBase};

/// Common address-space properties and their real independent allocation owners.
#[derive(Debug)]
pub struct Base {
    pub(super) node_id: Decoded<NodeId>,
    pub(super) node_class: NodeClass,
    pub(super) browse_name: Decoded<QualifiedName>,
    pub(super) display_name: Decoded<LocalizedText>,
    pub(super) description: Option<Decoded<LocalizedText>>,
    pub(super) write_mask: Option<u32>,
    pub(super) user_write_mask: Option<u32>,
}

impl NodeBase for Base {
    fn allocation_budget(&self) -> &ByteBudget {
        self.node_id.allocation_budget()
    }

    fn node_class(&self) -> NodeClass {
        self.node_class
    }

    fn node_id(&self) -> &NodeId {
        self.node_id.as_ref()
    }

    fn browse_name(&self) -> &QualifiedName {
        self.browse_name.as_ref()
    }

    fn display_name(&self) -> &LocalizedText {
        self.display_name.as_ref()
    }

    fn set_display_name(&mut self, display_name: Decoded<LocalizedText>) -> EncodingResult<()> {
        self.require_domain(&display_name)?;
        self.display_name = display_name;
        Ok(())
    }

    fn description(&self) -> Option<&LocalizedText> {
        self.description.as_ref().map(AsRef::as_ref)
    }

    fn set_description(&mut self, description: Decoded<LocalizedText>) -> EncodingResult<()> {
        self.require_domain(&description)?;
        self.description = Some(description);
        Ok(())
    }

    fn write_mask(&self) -> Option<WriteMask> {
        self.write_mask.map(WriteMask::from_bits_truncate)
    }

    fn set_write_mask(&mut self, write_mask: WriteMask) {
        self.write_mask = Some(write_mask.bits());
    }

    fn user_write_mask(&self) -> Option<WriteMask> {
        self.user_write_mask.map(WriteMask::from_bits_truncate)
    }

    fn set_user_write_mask(&mut self, user_write_mask: WriteMask) {
        self.user_write_mask = Some(user_write_mask.bits());
    }
}

impl Node for Base {
    fn get_attribute_max_age(
        &self,
        _timestamps_to_return: TimestampsToReturn,
        attribute_id: AttributeId,
        _index_range: &NumericRange,
        _data_encoding: &DataEncoding,
        _max_age: f64,
    ) -> EncodingResult<Option<Decoded<DataValue>>> {
        let result = match attribute_id {
            AttributeId::NodeClass => {
                Decoded::<Variant>::from(self.allocation_scope().finish(self.node_class as i32))
                    .into()
            }
            AttributeId::NodeId => Decoded::<DataValue>::try_from(&self.node_id)?,
            AttributeId::BrowseName => Decoded::<DataValue>::try_from(&self.browse_name)?,
            AttributeId::DisplayName => Decoded::<DataValue>::try_from(&self.display_name)?,
            AttributeId::Description => {
                let Some(value) = &self.description else {
                    return Ok(None);
                };
                Decoded::<DataValue>::try_from(value)?
            }
            AttributeId::WriteMask => {
                let Some(value) = self.write_mask else {
                    return Ok(None);
                };
                Decoded::<Variant>::from(self.allocation_scope().finish(value)).into()
            }
            AttributeId::UserWriteMask => {
                let Some(value) = self.user_write_mask else {
                    return Ok(None);
                };
                Decoded::<Variant>::from(self.allocation_scope().finish(value)).into()
            }
            _ => return Ok(None),
        };
        Ok(Some(result))
    }

    fn set_attribute(
        &mut self,
        attribute_id: AttributeId,
        value: &Variant,
    ) -> Result<(), StatusCode> {
        match (attribute_id, value) {
            (AttributeId::NodeClass, Variant::Int32(value)) => {
                let node_class = match *value {
                    1 => NodeClass::Object,
                    2 => NodeClass::Variable,
                    4 => NodeClass::Method,
                    8 => NodeClass::ObjectType,
                    16 => NodeClass::VariableType,
                    32 => NodeClass::ReferenceType,
                    64 => NodeClass::DataType,
                    128 => NodeClass::View,
                    _ => return Err(StatusCode::BadNodeClassInvalid),
                };
                self.node_class = node_class;
                Ok(())
            }
            (AttributeId::NodeId, Variant::NodeId(value)) => {
                let copy = Decoded::cloned(value.as_ref(), self.allocation_scope())
                    .map_err(|error| error.status())?;
                self.set_node_id(copy).map_err(|error| error.status())
            }
            (AttributeId::BrowseName, Variant::QualifiedName(value)) => {
                let copy = Decoded::cloned(value.as_ref(), self.allocation_scope())
                    .map_err(|error| error.status())?;
                self.set_browse_name(copy).map_err(|error| error.status())
            }
            (AttributeId::DisplayName, Variant::LocalizedText(value)) => {
                let copy = Decoded::cloned(value.as_ref(), self.allocation_scope())
                    .map_err(|error| error.status())?;
                self.set_display_name(copy).map_err(|error| error.status())
            }
            (AttributeId::Description, Variant::LocalizedText(value)) => {
                let copy = Decoded::cloned(value.as_ref(), self.allocation_scope())
                    .map_err(|error| error.status())?;
                self.set_description(copy).map_err(|error| error.status())
            }
            (AttributeId::WriteMask, Variant::UInt32(value)) => {
                self.write_mask = Some(*value);
                Ok(())
            }
            (AttributeId::UserWriteMask, Variant::UInt32(value)) => {
                self.user_write_mask = Some(*value);
                Ok(())
            }
            (
                AttributeId::NodeClass
                | AttributeId::NodeId
                | AttributeId::BrowseName
                | AttributeId::DisplayName
                | AttributeId::Description
                | AttributeId::WriteMask
                | AttributeId::UserWriteMask,
                _,
            ) => Err(StatusCode::BadTypeMismatch),
            _ => Err(StatusCode::BadAttributeIdInvalid),
        }
    }
}

impl Base {
    /// Accept already admitted properties from one original domain before any publication.
    pub fn new_full(
        node_id: Decoded<NodeId>,
        node_class: NodeClass,
        browse_name: Decoded<QualifiedName>,
        display_name: Decoded<LocalizedText>,
        description: Option<Decoded<LocalizedText>>,
        write_mask: Option<u32>,
        user_write_mask: Option<u32>,
    ) -> EncodingResult<Self> {
        let budget = node_id.allocation_budget();
        let same = |other: &ByteBudget| {
            ng_gateway_runtime::admission::ByteBudget::is_same_domain(budget, other)
        };
        if !same(browse_name.allocation_budget())
            || !same(display_name.allocation_budget())
            || description
                .as_ref()
                .is_some_and(|value| !same(value.allocation_budget()))
        {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Node properties belong to different allocation domains",
            ));
        }
        if node_id.is_null() || browse_name.is_null() || node_class == NodeClass::Unspecified {
            return Err(Error::new(
                StatusCode::BadNodeAttributesInvalid,
                "Node identity or browse name is invalid",
            ));
        }
        Ok(Self {
            node_id,
            node_class,
            browse_name,
            display_name,
            description,
            write_mask,
            user_write_mask,
        })
    }

    /// Create one real result scope in this node's existing original allocation domain.
    pub fn allocation_scope(&self) -> DecodeScope {
        DecodeScope::new(self.allocation_budget())
    }

    pub(super) fn require_domain<T>(&self, value: &Decoded<T>) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            self.allocation_budget(),
            value.allocation_budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Node property belongs to another allocation domain",
            ));
        }
        Ok(())
    }

    /// Validate the common properties before the address-space publication transaction.
    pub fn is_valid(&self) -> bool {
        !self.node_id.is_null()
            && !self.browse_name.is_null()
            && self.node_class != NodeClass::Unspecified
    }

    /// Replace an identity property; the address-space owner must update its indexes atomically.
    pub fn set_node_id(&mut self, node_id: Decoded<NodeId>) -> EncodingResult<()> {
        self.require_domain(&node_id)?;
        if node_id.is_null() {
            return Err(Error::new(
                StatusCode::BadNodeIdInvalid,
                "Node identity is null",
            ));
        }
        self.node_id = node_id;
        Ok(())
    }

    /// Replace a browse name without retaining the retired property's allocation credit.
    pub fn set_browse_name(&mut self, browse_name: Decoded<QualifiedName>) -> EncodingResult<()> {
        self.require_domain(&browse_name)?;
        if browse_name.is_null() {
            return Err(Error::new(
                StatusCode::BadBrowseNameInvalid,
                "Node browse name is null",
            ));
        }
        self.browse_name = browse_name;
        Ok(())
    }
}
