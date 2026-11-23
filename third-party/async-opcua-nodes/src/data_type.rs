// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! DataType nodes retain the original typed schema body instead of copying raw definitions.

use super::{
    base::Base,
    node::{Node, NodeBase},
};
use opcua_types::{
    admission::{DecodeScope, Decoded},
    numeric_range::NumericRange,
    AttributeId, DataEncoding, DataTypeDefinition, DataValue, EncodingResult, Error, StatusCode,
    TimestampsToReturn, Variant,
};

node_builder_impl!(DataTypeBuilder, DataType);
node_builder_impl_subtype!(DataTypeBuilder);

impl DataTypeBuilder {
    /// Set the fixed-size abstract flag.
    pub fn is_abstract(mut self, value: bool) -> Self {
        self.node.set_is_abstract(value);
        self
    }
    /// Set the fixed-size write mask.
    pub fn write_mask(mut self, value: WriteMask) -> Self {
        self.node.set_write_mask(value);
        self
    }
    /// Retain the actual already admitted schema body in this node's original domain.
    pub fn data_type_definition(mut self, value: DataTypeDefinition) -> EncodingResult<Self> {
        self.node.set_data_type_definition(Some(value))?;
        Ok(self)
    }
}

/// A DataType owns common properties and an optional original typed definition body.
#[derive(Debug)]
pub struct DataType {
    pub(super) base: Base,
    pub(super) is_abstract: bool,
    pub(super) data_type_definition: Option<DataTypeDefinition>,
}

node_base_impl!(DataType);

impl DataType {
    /// Validate the class and original schema domain before publication.
    pub fn new(
        base: Base,
        is_abstract: bool,
        definition: Option<DataTypeDefinition>,
    ) -> EncodingResult<Self> {
        if base.node_class() != NodeClass::DataType {
            return Err(Error::new(
                StatusCode::BadNodeClassInvalid,
                "Common properties have a different data type class",
            ));
        }
        let mut node = Self {
            base,
            is_abstract,
            data_type_definition: None,
        };
        node.set_data_type_definition(definition)?;
        Ok(node)
    }

    /// Check this complete node before publication.
    pub fn is_valid(&self) -> bool {
        self.base.is_valid() && self.base.node_class() == NodeClass::DataType
    }
    /// Read the fixed-size abstract flag.
    pub fn is_abstract(&self) -> bool {
        self.is_abstract
    }
    /// Update the fixed-size abstract flag.
    pub fn set_is_abstract(&mut self, value: bool) {
        self.is_abstract = value;
    }
    /// Borrow the original typed schema body without cloning its backing.
    pub fn data_type_definition(&self) -> Option<&DataTypeDefinition> {
        self.data_type_definition.as_ref()
    }

    /// Replace the original typed schema body, retiring only the previous observer.
    pub fn set_data_type_definition(
        &mut self,
        value: Option<DataTypeDefinition>,
    ) -> EncodingResult<()> {
        if let Some(value) = &value {
            let budget = match value {
                DataTypeDefinition::Structure(body) => body.allocation_budget(),
                DataTypeDefinition::Enum(body) => body.allocation_budget(),
            };
            if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                self.allocation_budget(),
                budget,
            ) {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "Schema definition belongs to another allocation domain",
                ));
            }
        }
        self.data_type_definition = value;
        Ok(())
    }
}

impl TryFrom<Base> for DataType {
    type Error = Error;
    fn try_from(base: Base) -> EncodingResult<Self> {
        Self::new(base, false, None)
    }
}

impl Node for DataType {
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
            AttributeId::DataTypeDefinition => {
                let Some(value) = &self.data_type_definition else {
                    return Ok(None);
                };
                // The immutable typed body already retains every actual payload allocation.
                let result =
                    DecodeScope::new(self.allocation_budget()).finish(Variant::from(value.clone()));
                Ok(Some(result.into()))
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
            (AttributeId::DataTypeDefinition, Variant::Empty) => self
                .set_data_type_definition(None)
                .map_err(|error| error.status()),
            (AttributeId::DataTypeDefinition, Variant::ExtensionObject(value)) => {
                let definition = DataTypeDefinition::try_from(value.clone())?;
                self.set_data_type_definition(Some(definition))
                    .map_err(|error| error.status())
            }
            (AttributeId::DataTypeDefinition, _) => Err(StatusCode::BadTypeMismatch),
            _ => self.base.set_attribute(attribute_id, value),
        }
    }
}
