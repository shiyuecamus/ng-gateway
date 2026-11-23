// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Variable type defaults and dimensions retain independent original-domain owners.

use super::{
    base::Base,
    node::{Node, NodeBase},
    value_shape::ValueShape,
};
use opcua_types::{
    admission::{cloning::AdmittedClone, DecodeScope, Decoded},
    array::values::Values,
    numeric_range::NumericRange,
    AttributeId, DataEncoding, DataValue, EncodingResult, Error, StatusCode, TimestampsToReturn,
    Variant,
};

node_builder_impl!(VariableTypeBuilder, VariableType);
node_builder_impl_generates_event!(VariableTypeBuilder);
node_builder_impl_subtype!(VariableTypeBuilder);

impl VariableTypeBuilder {
    /// Update the fixed-size abstract flag.
    pub fn is_abstract(mut self, value: bool) -> Self {
        self.node.set_is_abstract(value);
        self
    }
    /// Update the fixed-size write mask.
    pub fn write_mask(mut self, value: WriteMask) -> Self {
        self.node.set_write_mask(value);
        self
    }
    /// Retain an actually admitted data type identifier.
    pub fn data_type(mut self, value: Decoded<NodeId>) -> EncodingResult<Self> {
        self.node.set_data_type(value)?;
        Ok(self)
    }
    /// Retain the actual default value allocation owner.
    pub fn value(mut self, value: Decoded<Variant>) -> EncodingResult<Self> {
        self.node.set_value(value)?;
        Ok(self)
    }
    /// Retain the actual dimension allocation owner.
    pub fn array_dimensions(mut self, value: Option<Decoded<Vec<u32>>>) -> EncodingResult<Self> {
        self.node.set_array_dimensions(value)?;
        Ok(self)
    }
    /// Validate and update the fixed-size rank.
    pub fn value_rank(mut self, value: i32) -> EncodingResult<Self> {
        self.node.set_value_rank(value)?;
        Ok(self)
    }
}

/// A variable type owns its default value and each mutable metadata allocation separately.
#[derive(Debug)]
pub struct VariableType {
    pub(super) base: Base,
    pub(super) data_type: Decoded<NodeId>,
    pub(super) is_abstract: bool,
    pub(super) value_rank: i32,
    pub(super) value: Option<Decoded<DataValue>>,
    pub(super) array_dimensions: Option<Decoded<Vec<u32>>>,
}

node_base_impl!(VariableType);

impl VariableType {
    /// Validate the full class, original domains and declared value shape before publication.
    pub fn new(
        base: Base,
        data_type: Decoded<NodeId>,
        is_abstract: bool,
        value_rank: i32,
        value: Option<Decoded<DataValue>>,
        array_dimensions: Option<Decoded<Vec<u32>>>,
    ) -> EncodingResult<Self> {
        if base.node_class() != NodeClass::VariableType || data_type.is_null() {
            return Err(Error::new(
                StatusCode::BadNodeAttributesInvalid,
                "Variable type class or data type is invalid",
            ));
        }
        base.require_domain(&data_type)?;
        if let Some(value) = &value {
            base.require_domain(value)?;
        }
        if let Some(value) = &array_dimensions {
            base.require_domain(value)?;
        }
        ValueShape {
            rank: value_rank,
            dimensions: array_dimensions
                .as_ref()
                .map(|value| value.as_ref().as_slice()),
            value: value.as_ref().and_then(|value| value.value.as_ref()),
        }
        .validate()
        .map_err(|status| Error::new(status, "Variable type shape is invalid"))?;
        let array_dimensions = array_dimensions.filter(|value| value_rank > 0 || !value.is_empty());
        Ok(Self {
            base,
            data_type,
            is_abstract,
            value_rank,
            value,
            array_dimensions,
        })
    }

    /// Check the staged node before the admitted publication conversion.
    pub fn is_valid(&self) -> bool {
        self.base.is_valid()
            && self.base.node_class() == NodeClass::VariableType
            && !self.data_type.is_null()
            && ValueShape {
                rank: self.value_rank,
                dimensions: self.array_dimensions(),
                value: self.value().and_then(|value| value.value.as_ref()),
            }
            .validate()
            .is_ok()
    }
    /// Borrow the admitted data type identity without cloning its backing.
    pub fn data_type(&self) -> &NodeId {
        self.data_type.as_ref()
    }
    /// Replace the actual data type owner after original-domain validation.
    pub fn set_data_type(&mut self, value: Decoded<NodeId>) -> EncodingResult<()> {
        self.base.require_domain(&value)?;
        if value.is_null() {
            return Err(Error::new(
                StatusCode::BadDataTypeIdUnknown,
                "Variable type data type is null",
            ));
        }
        self.data_type = value;
        Ok(())
    }
    /// Read the fixed-size abstract flag.
    pub fn is_abstract(&self) -> bool {
        self.is_abstract
    }
    /// Update the fixed-size abstract flag.
    pub fn set_is_abstract(&mut self, value: bool) {
        self.is_abstract = value;
    }
    /// Read the fixed-size rank.
    pub fn value_rank(&self) -> i32 {
        self.value_rank
    }
    /// Validate the new metadata against the retained default before changing it.
    pub fn set_value_rank(&mut self, value: i32) -> EncodingResult<()> {
        ValueShape {
            rank: value,
            dimensions: self.array_dimensions(),
            value: self.value().and_then(|value| value.value.as_ref()),
        }
        .validate()
        .map_err(|status| Error::new(status, "Variable type rank conflicts with its value"))?;
        self.value_rank = value;
        Ok(())
    }
    /// Borrow the declared maximum dimensions without a hidden allocation.
    pub fn array_dimensions(&self) -> Option<&[u32]> {
        self.array_dimensions
            .as_ref()
            .map(|value| value.as_ref().as_slice())
    }
    /// Replace dimensions and retire the actual previous owner at the same transition.
    pub fn set_array_dimensions(&mut self, value: Option<Decoded<Vec<u32>>>) -> EncodingResult<()> {
        if let Some(value) = &value {
            self.base.require_domain(value)?;
        }
        ValueShape {
            rank: self.value_rank,
            dimensions: value.as_ref().map(|value| value.as_ref().as_slice()),
            value: self.value().and_then(|value| value.value.as_ref()),
        }
        .validate()
        .map_err(|status| Error::new(status, "Variable type dimensions conflict with its value"))?;
        self.array_dimensions = value.filter(|value| self.value_rank > 0 || !value.is_empty());
        Ok(())
    }
    /// Borrow the actual retained default sample.
    pub fn value(&self) -> Option<&DataValue> {
        self.value.as_ref().map(AsRef::as_ref)
    }
    /// Set a server-produced default with explicit current creation timestamps.
    pub fn set_value(&mut self, value: Decoded<Variant>) -> EncodingResult<()> {
        self.set_data_value(Some(value.map(DataValue::new_now)))
    }
    /// Preserve the complete supplied time/status provenance and exact value owner.
    pub fn set_data_value(&mut self, value: Option<Decoded<DataValue>>) -> EncodingResult<()> {
        if let Some(value) = &value {
            self.base.require_domain(value)?;
        }
        ValueShape {
            rank: self.value_rank,
            dimensions: self.array_dimensions(),
            value: value.as_ref().and_then(|value| value.value.as_ref()),
        }
        .validate()
        .map_err(|status| {
            Error::new(
                status,
                "Variable type default conflicts with its declared shape",
            )
        })?;
        self.value = value;
        Ok(())
    }
}

impl TryFrom<Base> for VariableType {
    type Error = Error;
    fn try_from(base: Base) -> EncodingResult<Self> {
        if base.node_class() != NodeClass::VariableType {
            return Err(Error::new(
                StatusCode::BadNodeClassInvalid,
                "Staged variable type has a different class",
            ));
        }
        let scope = DecodeScope::new(base.allocation_budget());
        // This unpublished builder state allocates no identifier/value backing.
        Ok(Self {
            base,
            data_type: scope.finish(NodeId::null()),
            is_abstract: false,
            value_rank: -1,
            value: None,
            array_dimensions: None,
        })
    }
}

impl Node for VariableType {
    fn get_attribute_max_age(
        &self,
        timestamps: TimestampsToReturn,
        attribute: AttributeId,
        range: &NumericRange,
        encoding: &DataEncoding,
        max_age: f64,
    ) -> EncodingResult<Option<Decoded<DataValue>>> {
        match attribute {
            AttributeId::Value => self
                .value
                .as_ref()
                .map(|value| {
                    value
                        .as_ref()
                        .select(range, timestamps, self.allocation_budget())
                        .map_err(|status| {
                            Error::new(status, "Cannot read admitted variable type default")
                        })
                })
                .transpose(),
            AttributeId::DataType => Decoded::<DataValue>::try_from(&self.data_type).map(Some),
            AttributeId::IsAbstract => {
                let value: Decoded<Variant> = DecodeScope::new(self.allocation_budget())
                    .finish(self.is_abstract)
                    .into();
                Ok(Some(value.into()))
            }
            AttributeId::ValueRank => {
                let value: Decoded<Variant> = DecodeScope::new(self.allocation_budget())
                    .finish(self.value_rank)
                    .into();
                Ok(Some(value.into()))
            }
            AttributeId::ArrayDimensions => self
                .array_dimensions
                .as_ref()
                .map(Decoded::<DataValue>::try_from)
                .transpose(),
            _ => self
                .base
                .get_attribute_max_age(timestamps, attribute, range, encoding, max_age),
        }
    }
    fn set_attribute(&mut self, attribute: AttributeId, value: &Variant) -> Result<(), StatusCode> {
        match (attribute, value) {
            (AttributeId::DataType, Variant::NodeId(value)) => {
                let scope = DecodeScope::new(self.allocation_budget());
                let id = value
                    .as_ref()
                    .try_clone(&scope)
                    .map_err(|error| error.status())?;
                self.set_data_type(scope.finish(id))
                    .map_err(|error| error.status())
            }
            (AttributeId::IsAbstract, Variant::Boolean(value)) => {
                self.is_abstract = *value;
                Ok(())
            }
            (AttributeId::ValueRank, Variant::Int32(value)) => {
                self.set_value_rank(*value).map_err(|error| error.status())
            }
            (AttributeId::Value, value) => {
                let scope = DecodeScope::new(self.allocation_budget());
                let value = value.try_clone(&scope).map_err(|error| error.status())?;
                self.set_value(scope.finish(value))
                    .map_err(|error| error.status())
            }
            (AttributeId::ArrayDimensions, Variant::Empty) => self
                .set_array_dimensions(None)
                .map_err(|error| error.status()),
            (AttributeId::ArrayDimensions, Variant::Array(array))
                if array.dimensions().is_none() =>
            {
                let Values::UInt32(values) = array.values() else {
                    return Err(StatusCode::BadTypeMismatch);
                };
                let scope = DecodeScope::new(self.allocation_budget());
                let values = values.try_clone(&scope).map_err(|error| error.status())?;
                self.set_array_dimensions(Some(scope.finish(values)))
                    .map_err(|error| error.status())
            }
            (
                AttributeId::DataType
                | AttributeId::IsAbstract
                | AttributeId::ValueRank
                | AttributeId::ArrayDimensions,
                _,
            ) => Err(StatusCode::BadTypeMismatch),
            _ => self.base.set_attribute(attribute, value),
        }
    }
}
